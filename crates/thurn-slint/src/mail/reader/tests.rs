//! Behaviour of the message pane and the message windows.
use super::{Pane, files, main, output};
use crate::{files::ANSWERS, mail::{list, message_window}, testing::Session, ui::{dialogs::MessageDialog, mail::{MessageWindow, SourceWindow}}, windows::Frame};
use slint::{ComponentHandle, Model, platform::Key};
use std::{rc::Rc, sync::Arc};
use thurn_store::store::{self, SEEN};

/// `count` stored messages per inbox, all read and with a body.
fn session(count: u32) -> anyhow::Result<Session> {
    Session::seeded("", |db, f| {
        for uid in 1..=count { put(db, f, uid, &format!("Subject: Message {uid}\r\n\r\nBody {uid}"), SEEN)?; }
        Ok(())
    })
}

/// Message with its text already here.
fn put(db: &store::Store, folder: i64, uid: u32, raw: &str, flags: u8) -> anyhow::Result<i64> {
    let raw = format!("From: Ann Example <ann@example.org>\r\nTo: Bob <bob@example.org>\r\nMessage-ID: <m{folder}-{uid}@x>\r\n{raw}");
    db.insert_headers(folder, &[store::parse_header(uid, raw.as_bytes(), Some(1_750_000_000 + i64::from(uid) * 3600), raw.len() as u32, flags)])?;
    db.store_body(folder, uid, raw.as_bytes())?;
    Ok(db.ids_for_uids(folder, &[uid])?[0])
}

fn pane(s: &Session) -> Rc<Pane> { main(&s.gui).unwrap() }
fn subject(p: &Pane) -> String { p.ui.get_subject().into() }

#[track_caller]
fn go(s: &Session, id: i64) {
    s.wait(|| list::contains(&s.gui, id));
    list::go_to(&s.gui, id);
    let p = pane(s);
    s.wait(|| p.ready() && p.id() == Some(id));
}

#[track_caller]
fn opened(s: &Session) -> (Rc<Pane>, MessageWindow) {
    let p = message_window::panes(&s.gui).pop().unwrap();
    s.wait(|| p.ready());
    (p, s.gui.frames.find().unwrap())
}

fn frame(p: &Pane) -> Rc<Frame> { p.frame.upgrade().unwrap() }

#[test]
fn reader_follows_the_selection() -> anyhow::Result<()> {
    let s = session(4)?;
    let p = pane(&s);
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3, 4])?;
    s.wait(|| list::contains(&s.gui, ids[3]));
    go(&s, ids[0]);
    assert_eq!((subject(&p).as_str(), p.ui.get_text().as_str()), ("Message 1", "Body 1"));
    assert_eq!((p.ui.get_sender().as_str(), p.ui.get_address().as_str(), p.ui.get_account().as_str()), ("Ann Example", "ann@example.org", "first"));
    s.shot(&s.gui.main_window(), "main-text");
    // The old message stays until the newest one is ready.
    for id in &ids[1..] { list::go_to(&s.gui, *id); }
    assert!(p.ui.get_held() && p.selected_text().is_none());
    assert_eq!(subject(&p), "Message 1");
    s.wait(|| p.ready());
    assert_eq!((subject(&p).as_str(), p.ui.get_text().as_str()), ("Message 4", "Body 4"));

    list::go_to(&s.gui, ids[0]);
    s.run("edit-select-all");
    s.run("select-thread");
    crate::mail::list::select_all(&s.gui);
    s.wait(|| p.ui.get_status() == "8 messages selected");
    assert!(!p.ui.get_shown());
    go(&s, ids[1]);

    // A hidden pane lets go of its message.
    s.gui.run("reading-pane", "hidden");
    s.settle();
    assert!(!p.ui.get_shown() && p.id().is_none());
    s.gui.run("reading-pane", "right");
    s.wait(|| p.ready() && subject(&p) == "Message 2");
    super::hidden(&s.gui);
    assert!(!p.ui.get_shown());
    super::refresh_message(&s.gui);
    s.wait(|| p.ready());

    s.db.insert_headers(s.first, &[store::parse_header(9, b"Subject: Later\r\n\r\n", Some(9), 50, SEEN)])?;
    let later = s.db.ids_for_uids(s.first, &[9])?[0];
    crate::mail::reload_rows(&s.gui);
    s.wait(|| list::contains(&s.gui, later));
    list::go_to(&s.gui, later);
    s.wait(|| p.ui.get_retry());
    assert_eq!(p.ui.get_status(), "Offline · This message hasn’t been downloaded");
    s.shot(&s.gui.main_window(), "retry");
    s.db.store_body(s.first, 9, b"Subject: Later\r\n\r\nArrived")?;
    s.click(&s.gui.main_window(), "Retry");
    s.wait(|| p.ready());
    assert_eq!(p.ui.get_text(), "Arrived");
    Ok(())
}

#[test]
fn text_selection_and_find() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| {
        put(db, f, 1, "Subject: A\r\n\r\nAlpha beta\r\nALPHA", SEEN)?;
        put(db, f, 2, "Subject: B\r\n\r\nNothing", SEEN)?;
        Ok(())
    })?;
    let (p, w) = (pane(&s), s.gui.main_window());
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    go(&s, ids[0]);
    s.run("find-message");
    s.labelled(&w, "Find in this message");
    for c in ["a", "l", "p", "h", "a"] { s.key(&w, c, &[]); }
    let found = |text| s.wait(|| p.selected_text().as_deref() == Some(text));
    s.wait(|| p.ui.get_find_note() == "2 found");
    found("Alpha");
    s.shot(&w, "find");
    s.key(&w, Key::Return, &[]);
    found("ALPHA");
    s.run("find-next");
    found("Alpha");
    s.run("find-prev");
    found("ALPHA");
    assert_eq!(s.gui.selected_text().as_deref(), Some("ALPHA"));
    go(&s, ids[1]);
    s.wait(|| p.ui.get_find_note() == "not found");
    assert!(p.selected_text().is_none());
    s.run("find-message");
    s.key(&w, Key::Escape, &[]);
    assert!(!p.ui.get_find_open());
    Ok(())
}

#[test]
fn mark_read_waits_and_respects_the_user() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| { for uid in 1..=3 { put(db, f, uid, &format!("Subject: Unread {uid}\r\n\r\nBody"), 0)?; } Ok(()) })?;
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
    let p = pane(&s);
    let delay = |seconds| {
        let mut cfg = (*s.gui.cfg()).clone();
        cfg.view.mark_read_seconds = seconds;
        s.gui.cfg.replace(Arc::new(cfg));
        s.gui.apply_view();
    };
    let seen = |id| s.db.row(id).unwrap().unwrap().flags & SEEN != 0;
    // The delay counts from when the message was shown. Show it that much earlier instead of waiting.
    let elapse = |p: &Pane| {
        let at = p.shown_at.get().expect("a timer runs");
        p.shown_at.set(at.checked_sub(s.gui.cfg().view.mark_read_delay()));
    };
    let mut cfg = (*s.gui.cfg()).clone();
    (cfg.view.smooth_scrolling, cfg.view.message_scroll_lines) = (false, Some(5.));
    s.gui.cfg.replace(Arc::new(cfg));
    delay(30);
    assert!(!p.ui.get_smooth() && p.ui.get_wheel_lines() == 5.);
    go(&s, ids[0]);
    assert!(p.shown_at.get().is_some());
    go(&s, ids[1]);
    s.settle();
    assert!(!seen(ids[1]));
    delay(1);
    elapse(&p);
    s.wait(|| seen(ids[1]));
    assert!(!seen(ids[0]));
    // An explicit mark wins over the timer.
    delay(30);
    go(&s, ids[2]);
    super::read_state_set(&s.gui, &[ids[2]], true);
    s.settle();
    assert!(p.shown_at.get().is_none() && !seen(ids[2]));
    delay(1);
    // Without a reading pane the window itself counts as reading.
    s.gui.run("reading-pane", "hidden");
    s.gui.open_related(s.db.row(ids[0])?.unwrap());
    let (related, _) = opened(&s);
    assert!(related.shown_at.get().is_none());
    s.gui.open_message(s.db.row(ids[0])?.unwrap());
    let (window, w) = opened(&s);
    s.wait(|| window.shown_at.get().is_some());
    elapse(&window);
    s.wait(|| seen(ids[0]));
    drop(w);
    Ok(())
}

#[test]
fn banners_tags_and_unsubscribe() -> anyhow::Result<()> {
    let s = Session::seeded("[[tag]]\nname = \"Work\"\ncolor = \"#3366cc\"\n", |db, f| {
        put(db, f, 1, "Subject: List *news*\r\nList-Id: News <news.example.org>\r\n\
            List-Unsubscribe: <mailto:leave@example.org?subject=stop>, <https://example.org/leave>\r\n\r\nSee https://example.org/a and http://xn--e1afmkfd.example/", SEEN)?;
        Ok(())
    })?;
    let p = pane(&s);
    let id = s.db.ids_for_uids(s.first, &[1])?[0];
    go(&s, id);
    let ui = &p.ui;
    assert_eq!((ui.get_list_id().as_str(), ui.get_unsubscribe().row_count()), ("News <news.example.org>", 2));
    assert_eq!(ui.get_unsubscribe().row_data(0).unwrap().text, "Email leave@example.org");
    assert_eq!(ui.get_links_label(), "2 Links");
    assert!(ui.get_links_warn());
    let w = s.gui.main_window();
    s.click(&w, "2 Links");
    s.labelled(&w, "Copy Address");
    s.shot(&w, "links");
    // A link with a warning asks first.
    let odd = ui.get_links().iter().find(|l| l.warnings.row_count() > 0).unwrap();
    ui.invoke_open_link(odd);
    let ask = s.window::<MessageDialog>();
    s.shot(&ask, "link-question");
    s.click(&ask, "Cancel");
    // A link that cannot open says so on the window of the click.
    s.gui.open_related(s.db.row(id)?.unwrap());
    let (own, window) = opened(&s);
    for link in ui.get_links().iter() {
        let warned = link.warnings.row_count() > 0;
        own.ui.invoke_open_link(link);
        if warned { s.click(&s.window::<MessageDialog>(), "Open Link"); }
        s.wait(|| s.gui.frames.find::<MessageDialog>().is_some_and(|d| d.get_heading() == "Could not open link"));
        assert!(frame(&own).blocked() && !frame(&p).blocked());
        let failed = s.window::<MessageDialog>();
        s.shot(&failed, "link-failed");
        s.click(&failed, "Close");
        assert!(!frame(&own).blocked());
    }
    s.key(&window, Key::Escape, &[]);
    s.key(&w, Key::Escape, &[]);
    s.click(&w, "More");
    // Places inside a popup count from its corner.
    let (at, more) = (s.labelled(&w, "Unsubscribe…").absolute_position(), s.labelled(&w, "More"));
    let (corner, size) = (more.absolute_position(), more.size());
    let position = slint::LogicalPosition::new(corner.x + at.x + 20., corner.y + size.height + 2. + at.y + 10.);
    let button = slint::platform::PointerEventButton::Left;
    w.window().dispatch_event(slint::platform::WindowEvent::PointerPressed { position, button });
    w.window().dispatch_event(slint::platform::WindowEvent::PointerReleased { position, button });
    s.settle();
    s.labelled(&w, "Draft Email…");
    s.shot(&w, "unsubscribe");
    s.key(&w, Key::Escape, &[]);

    s.gui.run("tag-1", "");
    s.wait(|| ui.get_tags().row_count() == 1);
    assert_eq!(ui.get_tags().row_data(0).unwrap().name, "Work");
    assert!(ui.get_can_vip() && !ui.get_vip());
    ui.invoke_toggle_vip();
    s.settle();
    assert!(ui.get_vip());

    let junk = s.db.upsert_folder("first", "Junk", None, Some("junk"), true)?;
    let spam = put(&s.db, junk, 1, "Subject: Spam\r\n\r\nBuy", SEEN)?;
    s.gui.open_related(s.db.row(spam)?.unwrap());
    let (own, _) = opened(&s);
    assert_eq!(own.ui.get_spam(), "This message is in Junk.");
    Ok(())
}

#[test]
fn conversation_opens_on_demand() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| {
        put(db, f, 1, "Subject: Plan\r\n\r\nFirst", SEEN)?;
        put(db, f, 2, &format!("Subject: Re: Plan\r\nReferences: <m{f}-1@x>\r\n\r\nSecond\r\n> First"), 0)?;
        put(db, f, 3, "Subject: Other\r\n\r\nAlone", SEEN)?;
        Ok(())
    })?;
    let g = &s.gui;
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
    if !g.threaded.get() { s.run("threads"); }
    let p = pane(&s);
    go(&s, ids[0]);
    s.wait(|| p.ui.get_related_count() == 2);
    let w = g.main_window();
    s.click(&w, "2 messages");
    let row = p.ui.get_related().row_data(0).unwrap();
    assert!(row.title.contains("Re: Plan") && row.unread && !row.open);
    p.ui.invoke_related_toggled(0);
    s.wait(|| format!("{:?}", p.ui.get_related().row_data(0).unwrap().text).contains("Second"));
    // Reopening uses the already retained result synchronously.
    p.ui.invoke_related_toggled(0);
    p.ui.invoke_related_toggled(0);
    assert!(format!("{:?}", p.ui.get_related().row_data(0).unwrap().text).contains("Second"));
    // Changed bodies invalidate even a collapsed conversation item.
    p.ui.invoke_related_toggled(0);
    p.invalidate_related(Some(ids[1]));
    p.ui.invoke_related_toggled(0);
    assert!(format!("{:?}", p.ui.get_related().row_data(0).unwrap().text).contains("Loading"));
    s.wait(|| format!("{:?}", p.ui.get_related().row_data(0).unwrap().text).contains("Second"));
    s.shot(&w, "conversation");
    s.run("threads");
    s.wait(|| p.ui.get_related_count() == 0);
    s.run("threads");
    s.wait(|| p.ui.get_related_count() == 2);
    p.ui.set_related_open(true);
    p.ui.invoke_related_opened();
    p.ui.invoke_related_show(0);
    s.wait(|| p.ready() && p.id() == Some(ids[1]));
    // A conversation window starts open, a plain one has no list.
    s.run("open-window");
    assert_eq!(opened(&s).0.ui.get_related_count(), 0);
    s.run("open-conversation");
    let (own, window) = opened(&s);
    assert!(own.conversation && own.ui.get_related_open() && own.ui.get_related().row_count() == 1);
    s.shot(&window, "conversation-window");
    own.ui.invoke_related_show(0);
    s.wait(|| message_window::panes(g).len() == 3);
    assert_eq!(opened(&s).0.id(), Some(ids[0]));
    Ok(())
}

#[test]
fn images_and_encrypted_mail() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| {
        put(db, f, 1, "Subject: Picture\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nLook\r\n\
            --b\r\nContent-Type: image/png; name=dot.png\r\nContent-Transfer-Encoding: base64\r\nContent-Disposition: inline; filename=dot.png\r\n\r\n\
            iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==\r\n--b--\r\n", SEEN)?;
        put(db, f, 2, "Subject: Secret\r\nContent-Type: multipart/encrypted; protocol=\"application/pgp-encrypted\"; boundary=b\r\n\r\n\
            --b\r\nContent-Type: application/pgp-encrypted\r\n\r\nVersion: 1\r\n--b\r\nContent-Type: application/octet-stream\r\n\r\n\
            -----BEGIN PGP MESSAGE-----\r\n\r\nAAAA\r\n-----END PGP MESSAGE-----\r\n--b--\r\n", SEEN)?;
        Ok(())
    })?;
    let p = pane(&s);
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    go(&s, ids[0]);
    s.settle();
    s.shot(&s.gui.main_window(), "image");
    // The worker page has no picture list, only the plain text pane does.
    assert_eq!(p.ui.get_images().row_count(), usize::from(cfg!(not(feature = "blitz"))));
    go(&s, ids[1]);
    s.shot(&s.gui.main_window(), "encrypted");
    assert!(p.ui.get_notices().row_count() > 0 && !p.ui.get_can_browse());
    assert_eq!(p.ui.get_images().row_count(), 0);
    Ok(())
}

const FILES: &str = "Subject: Files\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nSee files\r\n\
    --b\r\nContent-Type: text/csv; name=data.csv\r\nContent-Disposition: attachment; filename=data.csv\r\n\r\n1,2\r\n\
    --b\r\nContent-Type: application/octet-stream; name=run.exe\r\nContent-Disposition: attachment; filename=run.exe\r\n\r\nMZ\r\n--b--\r\n";

#[test]
fn attachments_open_save_and_wait_for_the_scan() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| { put(db, f, 1, FILES, SEEN)?; put(db, f, 2, "Subject: None\r\n\r\nx", SEEN)?; Ok(()) })?;
    let (g, p, w) = (&s.gui, pane(&s), s.gui.main_window());
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    go(&s, ids[0]);
    let ui = &p.ui;
    let status = || w.global::<crate::ui::mail::Shell>().get_status();
    assert!(ui.get_files_label().starts_with("2 attachments · ") && ui.get_files_label().ends_with("data.csv, run.exe"));
    let list = ui.get_files();
    assert!(list.row_data(0).unwrap().can_open && !list.row_data(1).unwrap().can_open);
    assert!(list.row_data(1).unwrap().details.ends_with("Save only (can run code)"));
    assert!(ui.get_scan().text.is_empty() && ui.get_files_on() && ui.get_save_all());
    ui.set_files_open(true);
    s.shot(&w, "attachments");
    let out = tempfile::tempdir()?;
    let answer = |path: std::path::PathBuf| ANSWERS.with_borrow_mut(|a| a.push_back(vec![path]));
    answer(out.path().join("copy.csv"));
    ui.invoke_save_file(0);
    s.wait(|| status().starts_with("saved "));
    assert_eq!(std::fs::read(out.path().join("copy.csv"))?.trim_ascii(), b"1,2");
    answer(out.path().into());
    s.click(&w, "Save All…");
    s.wait(|| status().starts_with("saved 2 attachments in "));
    assert!(out.path().join("run.exe").exists());
    go(&s, ids[1]);
    s.run("save-attachments");
    assert_eq!(status(), "this message has no attachments");

    // With a scanner chosen the files wait for a verdict.
    let mut text = std::fs::read_to_string(&g.paths.config_file)?;
    text = text.replace("spam = \"off\"\n", "spam = \"off\"\nvirus = \"console\"\n");
    thurn_base::platform::filesystem::replace_private(&g.paths.config_file, text.as_bytes())?;
    g.cfg.replace(Arc::new(thurn_app::config::Config::load(&g.paths.config_file)?));
    go(&s, ids[0]);
    let scan = ui.get_scan();
    assert!(!scan.text.is_empty() && !scan.button.is_empty(), "{scan:?}");
    s.shot(&w, "scan");
    let hash = p.files.hash();
    s.db.record_malware_scan(ids[0], &hash, Some("Eicar"))?;
    s.wait(|| ui.get_scan().text.contains("Suspicious message."));
    assert!(!ui.get_files_on() && ui.get_files_status() == "Blocked · threat detected");
    s.shot(&w, "blocked");
    assert!(files::drag_copy(&g.paths, ids[0], 0, None, &hash).is_err());
    s.db.record_malware_scan(ids[0], &hash, None)?;
    super::refresh_message(g);
    s.wait(|| p.ready() && ui.get_files_status() == "Scanned");
    assert_eq!(ui.get_rescan(), "Rescan Attachments");
    let copy = files::drag_copy(&g.paths, ids[0], 0, None, &hash)?;
    assert_eq!(copy.file_name().unwrap(), "data.csv");
    // The side bar opens a message with its files.
    message_window::open_files(g, s.db.row(ids[0])?.unwrap());
    let (own, window) = opened(&s);
    assert!(own.ui.get_files_open());
    s.shot(&window, "message-window");
    Ok(())
}

#[test]
fn message_windows_run_their_own_commands() -> anyhow::Result<()> {
    let s = session(3)?;
    let g = &s.gui;
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
    go(&s, ids[0]);
    s.run("open-window");
    let (p, w) = opened(&s);
    assert_eq!(frame(&p).title(), "Message 1 — first");
    go(&s, ids[1]);
    let row = |id| s.db.row(id).unwrap().unwrap();
    // The window acts on its own message, whatever the list selects.
    s.key(&w, "j", &[Key::Control]);
    s.wait(|| row(ids[0]).flags & store::FLAGGED != 0);
    assert_eq!(row(ids[1]).flags & store::FLAGGED, 0);
    assert_eq!(list::selected_row(g).unwrap().id, ids[1]);
    s.key(&w, "f", &[Key::Control]);
    assert!(p.ui.get_find_open() && !pane(&s).ui.get_find_open());
    s.key(&w, Key::Escape, &[]);
    assert!(!p.ui.get_find_open() && frame(&p).is_open());
    // Other message commands select it first.
    #[cfg(target_os = "macos")]
    s.key(&w, "U", &[Key::Control, Key::Shift]);
    #[cfg(not(target_os = "macos"))]
    s.key(&w, "m", &[Key::Control]);
    s.wait(|| row(ids[0]).flags & SEEN == 0);
    assert_eq!(list::selected_row(g).unwrap().id, ids[0]);
    assert!(row(ids[1]).flags & SEEN != 0);
    go(&s, ids[1]);
    message_window::raise(g);
    assert_eq!(list::selected_row(g).unwrap().id, ids[0]);

    let mut cfg = (*g.cfg()).clone();
    cfg.accounts[0].display_name = Some("Work & Travel".into());
    g.cfg.replace(Arc::new(cfg));
    g.apply_view();
    s.settle();
    assert_eq!((p.ui.get_account().as_str(), frame(&p).title().as_str()), ("Work & Travel", "Message 1 — Work & Travel"));
    let gone = Rc::downgrade(&p);
    drop((p, w));
    crate::mail::close_messages(g, &[ids[0]]);
    s.settle();
    assert!(message_window::panes(g).is_empty() && gone.upgrade().is_none());
    Ok(())
}

#[test]
fn message_files_open_without_an_import() -> anyhow::Result<()> {
    let s = session(2)?;
    let (g, dir) = (&s.gui, tempfile::tempdir()?);
    let path = dir.path().join("a.eml");
    std::fs::write(&path, "From: Someone <sender@example.org>\r\nTo: alias@example.org\r\nSubject: Forwarded\r\nDate: Mon, 1 Jun 2026 10:00:00 +0000\r\n\r\nHello")?;
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![path]));
    s.run("open-file");
    s.wait(|| !message_window::panes(g).is_empty());
    let (p, w) = opened(&s);
    assert_eq!((subject(&p).as_str(), p.ui.get_account().as_str(), frame(&p).title().as_str()), ("Forwarded", "", "Forwarded"));
    assert_eq!(p.ui.get_notices().row_data(0).unwrap().text, "Opened from a file: not checked like your mail");
    assert!(!p.ui.get_has_browser());
    let cmd = w.global::<crate::ui::mail::Cmd>();
    assert!(!cmd.invoke_enabled(0, "reply".into()) && cmd.invoke_enabled(0, "source".into()) && cmd.invoke_enabled(0, "edit-copy".into()));
    cmd.invoke_run("source".into(), "".into());
    let source = s.window::<SourceWindow>();
    assert!(source.get_text().contains("Subject: Forwarded") && source.get_heading() == "Source — Forwarded");
    s.shot(&source, "source");
    let hit = source.invoke_find("hello".into(), 0);
    assert_eq!(&source.get_text()[hit.start as usize..hit.end as usize], "Hello");
    assert_eq!(source.invoke_find("nowhere".into(), 0).start, -1);
    let copy = dir.path().join("copy.eml");
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![copy.clone()]));
    source.invoke_save();
    s.wait(|| copy.exists());

    let raw = Arc::downgrade(&g.files.borrow()[&-1]);
    let gone = Rc::downgrade(&p);
    s.key(&w, Key::Escape, &[]);
    drop((p, w, source));
    s.wait(|| g.files.borrow().is_empty() && raw.upgrade().is_none() && gone.upgrade().is_none());
    assert!(g.frames.find::<SourceWindow>().is_none());

    message_window::open_eml(g, &dir.path().join("missing.eml"));
    s.wait(|| g.main_window().global::<crate::ui::mail::Shell>().get_status().starts_with("can't read "));
    Ok(())
}

#[test]
fn source_and_exports_follow_the_selection() -> anyhow::Result<()> {
    let s = session(3)?;
    let g = &s.gui;
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
    go(&s, ids[0]);
    // The selection moves on before the source is there.
    g.run("source", "");
    list::go_to(g, ids[1]);
    g.run("headers", "");
    let w = s.window::<SourceWindow>();
    s.settle();
    assert_eq!(w.get_heading(), "Headers — Message 2");
    assert!(!w.get_text().contains("Body"));
    assert_eq!(g.frames.all().iter().filter(|f| f.title().starts_with("Source")).count(), 0);

    let dir = tempfile::tempdir()?;
    let (pdf, eml) = (dir.path().join("a.pdf"), dir.path().join("a.eml"));
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![eml.clone()]));
    s.run("save-messages");
    s.wait(|| eml.exists());
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![pdf.clone()]));
    s.run("export-pdf");
    let ask = s.window::<MessageDialog>();
    s.shot(&ask, "export-question");
    s.click(&ask, "Choose File…");
    s.wait(|| std::fs::read(&pdf).is_ok_and(|b| b.starts_with(b"%PDF") && b.len() > 500));
    g.output_messages(&g.main_frame().unwrap(), ids.clone(), "Messages", output::Output::Eml);
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![dir.path().into()]));
    s.wait(|| std::fs::read_dir(dir.path()).unwrap().count() == 5);
    Ok(())
}

#[test]
fn notifications_open_the_mailbox_of_the_message() -> anyhow::Result<()> {
    let s = session(2)?;
    let g = &s.gui;
    let id = s.db.ids_for_uids(s.second, &[1])?[0];
    crate::mail::folders_loaded(g, s.db.folders()?);
    g.show_notification(id);
    s.wait(|| list::selected_row(g).is_some_and(|r| r.id == id));
    assert!(g.view.get() == thurn_app::mailbox::View::Folder(s.second));
    g.show_notification(9999);
    assert_eq!(g.main_window().global::<crate::ui::mail::Shell>().get_status(), "This message is no longer available.");
    Ok(())
}

fn invitation(method: &str, sequence: u32) -> String {
    format!("Subject: Invite\r\nContent-Type: text/calendar; method={method}\r\n\r\nBEGIN:VCALENDAR\r\nVERSION:2.0\r\nPRODID:-//x//x//EN\r\nMETHOD:{method}\r\n\
        BEGIN:VEVENT\r\nUID:meeting-1\r\nSEQUENCE:{sequence}\r\nDTSTAMP:20260601T100000Z\r\nDTSTART:20300601T100000Z\r\nDTEND:20300601T110000Z\r\n\
        SUMMARY:Budget *talk*\r\nLOCATION:Room 1\r\nORGANIZER;CN=Ann Example:mailto:ann@example.org\r\n\
        ATTENDEE;CN=First;PARTSTAT=NEEDS-ACTION:mailto:first@example.org\r\nATTENDEE;CN=Cleo;PARTSTAT=ACCEPTED:mailto:cleo@example.org\r\n\
        END:VEVENT\r\nEND:VCALENDAR\r\n")
}

#[test]
fn invitations_offer_the_calendars_of_the_account() -> anyhow::Result<()> {
    let s = Session::seeded("", |db, f| { put(db, f, 1, &invitation("REQUEST", 0), SEEN)?; put(db, f, 2, "Subject: No\r\n\r\nx", SEEN)?; Ok(()) })?;
    let (g, p, w) = (&s.gui, pane(&s), s.gui.main_window());
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    go(&s, ids[0]);
    let head = |p: &Pane| format!("{:?}", p.ui.get_invite().head);
    assert!(p.ui.get_invited() && head(&p).contains("Budget *talk*") && head(&p).contains("Room 1"), "{}", head(&p));
    assert_eq!(p.ui.get_invite().note, "Turn on calendars (Account Settings → Calendar) to add it.");
    s.shot(&w, "invitation");
    go(&s, ids[1]);
    assert!(!p.ui.get_invited());
    // From a file, the receiving account is a question.
    let dir = tempfile::tempdir()?;
    let path = dir.path().join("i.eml");
    std::fs::write(&path, format!("From: Ann <ann@example.org>\r\nTo: first@example.org\r\n{}", invitation("REQUEST", 0)))?;
    g.open_eml(&path);
    s.wait(|| !message_window::panes(g).is_empty());
    let (own, window) = opened(&s);
    assert_eq!(own.ui.get_invite().note, "Choose the account that received this message.");
    s.click(&window, "first");
    assert!(own.ui.get_invite().choices.row_count() == 0 && own.ui.get_invited());
    Ok(())
}

#[cfg(feature = "blitz")]
mod html {
    use super::*;
    use thurn_blitz::Event;

    fn html(body: &str) -> String { format!("Content-Type: text/html\r\n\r\n{body}") }

    #[track_caller]
    fn painted(s: &Session, p: &Pane) {
        s.wait(|| p.ready() && (p.page_ready() || !p.ui.get_page()));
        assert!(p.ui.get_page(), "worker did not start or gave up, text shown");
    }

    fn corner(p: &Pane) -> [u8; 3] {
        let tile = p.ui.get_tiles().iter().find(|t| t.x == 0. && t.y == 0.).unwrap();
        let pixels = tile.image.to_rgba8().unwrap();
        let c = pixels.as_slice()[0];
        [c.r, c.g, c.b]
    }

    #[test]
    #[ignore = "requires THURN_TEST_BLITZ_BIN, a built thurn"]
    fn worker_paints_and_fails_over_to_text() -> anyhow::Result<()> {
        let deep = "<div>".repeat(200);
        let s = Session::seeded("", |db, f| {
            put(db, f, 1, &format!("Subject: Page\r\n{}", html(&format!("<p>Alpha</p>{}<p>ALPHA</p>", "<p>Line</p>".repeat(140)))), SEEN)?;
            put(db, f, 2, "Subject: Both\r\nContent-Type: multipart/alternative; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\n\
                <script>hidden()</script>Plain <b>literal</b>\r\n--b\r\nContent-Type: text/html\r\n\r\n\
                <p><a href=\"https://other.example/report\"><strong>HTML alternative</strong></a></p>\r\n--b--\r\n", SEEN)?;
            put(db, f, 3, &format!("Subject: Deep\r\n{}", html(&format!("{deep}Worker fallback"))), SEEN)?;
            Ok(())
        })?;
        let (g, p, w) = (&s.gui, pane(&s), s.gui.main_window());
        let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
        go(&s, ids[0]);
        painted(&s, &p);
        let ui = &p.ui;
        assert!(ui.get_page() && ui.get_view() == "clean" && ui.get_page_height() > 1500.);
        let initial_worker = p.worker_pid();
        assert_eq!(super::super::drawn(g), Some(true));
        s.shot(&w, "main-html");
        ui.set_find_text("alpha".into());
        p.find_text();
        s.wait(|| ui.get_find_note() == "2 found");
        s.run("find-next");
        s.wait(|| ui.get_scroll_y() < -1000.);
        assert_eq!(p.selected_text().as_deref(), Some("ALPHA"));
        s.run("find-prev");
        s.wait(|| ui.get_scroll_y() > -100.);
        ui.set_find_text("".into());
        p.find_text();
        // Zoom keeps the page, a new width starts it again.
        let height = ui.get_page_height();
        s.run("zoom-in");
        s.run("zoom-in");
        s.wait(|| ui.get_page_height() > height * 1.1);
        s.run("zoom-reset");
        s.wait(|| ui.get_page_height() == height);
        painted(&s, &p);
        ui.invoke_select_all();
        s.wait(|| p.selected_text().is_some_and(|t| t.starts_with("Alpha\nLine\nLine")));
        // Double click picks a word, a drag picks a range.
        let click = |x, y| { ui.invoke_pressed(x, y); ui.invoke_released(x, y, false); };
        click(24., 16.);
        click(24., 16.);
        s.wait(|| p.selected_text().as_deref() == Some("Alpha"));
        ui.invoke_pressed(13., 16.);
        ui.invoke_dragged(86., 100.);
        ui.invoke_released(86., 100., false);
        s.wait(|| p.selected_text().is_some_and(|t| t.contains("Line")));

        s.click(&w, "Original");
        painted(&s, &p);
        s.wait(|| ui.get_has_colors());
        let own = corner(&p);
        ui.invoke_colors_clicked();
        s.wait(|| corner(&p) == [255; 3] && ui.get_sender_colors());
        ui.invoke_colors_clicked();
        s.wait(|| corner(&p) == own);
        s.click(&w, "Text");
        s.wait(|| p.ready() && ui.get_view() == "text");
        ui.invoke_select_all();
        s.wait(|| p.selected_text().is_some_and(|t| t.contains("Alpha")));

        list::go_to(g, ids[1]);
        assert!(ui.get_held() && subject(&p) == "Page");
        painted(&s, &p);
        assert_eq!(subject(&p), "Both");
        assert_eq!(p.worker_pid(), initial_worker, "selection and view changes reuse the renderer");
        assert!(!ui.get_has_selection(), "old document selection must not survive replacement");
        p.enqueue(Event::Click(22., 17.));
        s.wait(|| ui.get_link_rev() > 0);
        assert_eq!((ui.get_link().title.as_str(), ui.get_link().target.as_str()), ("other.example", "https://other.example/report"));
        s.settle();
        s.shot(&w, "link");
        ui.invoke_hovered(22., 17.);
        s.wait(|| ui.get_over_link());

        g.open_related(s.db.row(ids[0])?.unwrap());
        let (own, window) = opened(&s);
        painted(&s, &own);
        own.kill_worker();
        s.wait(|| !own.ui.get_page());
        assert!(own.ui.get_text().contains("Alpha") && !own.ui.get_has_colors());
        assert!(s.labelled(&window, "Message text").size().height > 1000.);
        s.shot(&window, "fallback");
        assert!(p.page_ready());
        go(&s, ids[2]);
        assert!(!ui.get_page() && ui.get_text().contains("Worker fallback"));
        go(&s, ids[0]);
        painted(&s, &p);
        Ok(())
    }
}

#[cfg(feature = "blitz")]
/// Runs `test` alone with a fake spam filter first in PATH. None outside, else the log of its calls.
#[cfg(unix)]
fn trainer(test: &str, code: u8) -> anyhow::Result<Option<std::path::PathBuf>> {
    let path = std::env::var_os("PATH").unwrap_or_default();
    let dir = tempfile::tempdir()?;
    let exe = dir.path().join("bogofilter");
    std::fs::write(&exe, format!("#!/bin/sh\nprintf '%s\\n' \"$3\" >> \"$0.calls\"\nsleep 0.3\nexit {code}\n"))?;
    std::fs::set_permissions(&exe, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    let ours = std::env::join_paths(std::iter::once(dir.path().to_owned()).chain(std::env::split_paths(&path)))?;
    if !crate::testing::alone(&format!("mail::reader::tests::{test}"), &[("PATH", &ours)]) { return Ok(None); }
    Ok(std::env::split_paths(&path).next().map(|d| d.join("bogofilter.calls")))
}

/// Turn the filter on. Commands stay in the queue of a settings change.
#[cfg(unix)]
fn hold_commands(s: &Session) {
    let g = &s.gui;
    g.cfg.replace_with(|c| {
        let mut c = (**c).clone();
        c.filters.spam = thurn_app::config::FilterMode::Auto;
        Arc::new(c)
    });
    if let Some(mut engine) = g.engine.current.take() { engine.stop(); }
    g.engine.applying.set(true);
    g.network.set_online(true);
}

#[cfg(unix)]
fn moves(s: &Session, id: i64) -> usize {
    s.gui.engine.pending.borrow().iter().filter(|(_, cmd)| matches!(cmd, thurn_mail::sync::Cmd::Act { id: i, .. } if *i == id)).count()
}

#[cfg(unix)]
fn junk_folder(s: &Session) -> anyhow::Result<i64> {
    let junk = s.db.upsert_folder("first", "Junk", None, Some("junk"), true)?;
    s.gui.reload_folders();
    s.wait(|| s.gui.folder_state.list.borrow().iter().any(|f| f.id == junk));
    Ok(junk)
}

#[cfg(unix)]
#[test]
fn junk_keeps_undo_after_the_selection_moved() -> anyhow::Result<()> {
    use thurn_mail::actions::Target;
    let Some(calls) = trainer("junk_keeps_undo_after_the_selection_moved", 0)? else { return Ok(()) };
    let s = session(4)?;
    let g = &s.gui;
    junk_folder(&s)?;
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    go(&s, ids[0]);
    let row = s.db.row(ids[0])?.unwrap();
    g.open_related(row.clone());
    opened(&s);
    hold_commands(&s);
    g.act_on(vec![row.clone()], Target::Junk);
    // Row leaves while the filter still learns.
    assert!(!g.spam_pending.borrow().is_empty() && !list::contains(g, ids[0]));
    list::go_to(g, ids[1]);
    g.act_on(vec![row], Target::Junk);
    s.wait(|| g.spam_pending.borrow().is_empty());
    assert_eq!(std::fs::read_to_string(calls)?, "-s\n");
    assert_eq!(g.last_act.borrow().as_ref().unwrap().0.len(), 1);
    assert_eq!(list::selected_ids(g), [ids[1]]);
    assert!(!list::contains(g, ids[0]));
    s.wait(|| message_window::panes(g).is_empty());
    assert_eq!(moves(&s, ids[0]), 1);
    Ok(())
}

#[cfg(unix)]
#[test]
fn failed_spam_training_is_reported() -> anyhow::Result<()> {
    if trainer("failed_spam_training_is_reported", 1)?.is_none() { return Ok(()); }
    let s = session(4)?;
    let g = &s.gui;
    junk_folder(&s)?;
    let ids = s.db.ids_for_uids(s.first, &[1, 2, 3])?;
    go(&s, ids[0]);
    hold_commands(&s);
    let rows = ids.iter().map(|id| Ok(s.db.row(*id)?.unwrap())).collect::<anyhow::Result<_>>()?;
    g.act_on(rows, thurn_mail::actions::Target::Junk);
    assert!(ids.iter().all(|id| !list::contains(g, *id)));
    s.wait(|| g.spam_pending.borrow().is_empty());
    assert!(g.activity.borrow().iter().any(|e| e.error && e.text.contains("Spam training failed")));
    assert!(ids.iter().all(|id| moves(&s, *id) == 1));
    Ok(())
}

#[cfg(unix)]
#[test]
fn late_not_spam_result_leaves_the_next_message_alone() -> anyhow::Result<()> {
    let Some(calls) = trainer("late_not_spam_result_leaves_the_next_message_alone", 0)? else { return Ok(()) };
    let s = session(1)?;
    let g = &s.gui;
    let junk = junk_folder(&s)?;
    let first = put(&s.db, junk, 1, "Subject: Junk 1\r\n\r\nHello", SEEN)?;
    let second = put(&s.db, junk, 2, "Subject: Junk 2\r\n\r\nHello", SEEN)?;
    assert!(crate::mail::folders::select_folder(g, junk));
    hold_commands(&s);
    go(&s, first);
    let p = pane(&s);
    assert!(!p.ui.get_spam().is_empty());
    for _ in 0..2 { p.ui.invoke_not_spam(); }
    go(&s, second);
    s.wait(|| g.spam_pending.borrow().is_empty());
    s.settle();
    assert_eq!(std::fs::read_to_string(calls)?, "-n\n");
    assert_eq!((subject(&p).as_str(), moves(&s, first), moves(&s, second)), ("Junk 2", 1, 0));
    assert!(!p.ui.get_spam().is_empty() && g.last_act.borrow().is_some());
    Ok(())
}

#[test]
fn short_windows_keep_a_usable_body() -> anyhow::Result<()> {
    let s = session(1)?;
    let id = s.db.ids_for_uids(s.first, &[1])?[0];
    s.gui.open_related(s.db.row(id)?.unwrap());
    let (p, w) = opened(&s);
    for (width, height) in [(900., 800.), (420., 240.)] {
        w.window().dispatch_event(slint::platform::WindowEvent::Resized { size: slint::LogicalSize::new(width, height) });
        // The rows of a message exist only after a render or a look for them.
        s.labelled(&w, "Message text");
        s.settle();
        s.shot(&w, &format!("window-{width}"));
        assert!(p.body_size().1 >= 96., "{:?}", p.body_size());
    }
    Ok(())
}

#[cfg(feature = "tasks")]
#[test]
fn linked_tasks_follow_mail_selection_and_replies_in_one_account() -> anyhow::Result<()> {
    use thurn_pim::calendar::{self as cal, Assignment, MailSource, TaskAction, TaskEdit, Workflow};
    let s = Session::seeded("", |db, folder| {
        for (uid, headers) in [(1, "Message-ID: <original@x>"), (2, "Message-ID: <reply@x>\r\nReferences: <original@x>")] {
            let raw = format!("From: Ann Example <ann@example.org>\r\nSubject: Proposal\r\n{headers}\r\n\r\nPlease review by 2090-02-01.");
            db.insert_headers(folder, &[store::parse_header(uid, raw.as_bytes(), Some(100 + i64::from(uid)), 140, SEEN)])?;
            db.store_body(folder, uid, raw.as_bytes())?;
        }
        Ok(())
    })?;
    let g = &s.gui;
    let account = g.cfg().pim_account(thurn_app::config::LOCAL_PIM)?;
    thurn_mail::send::block_on(cal::create_collection(&account, &g.paths, cal::CollectionKind::Mixed, None, "Work", ""))?;
    let list = cal::calendars(&s.db)?.remove(0);
    let ids = s.db.ids_for_uids(s.first, &[1, 2])?;
    let row = s.db.row(ids[0])?.unwrap();
    let source = MailSource::capture(&s.db, &row)?;
    let other = s.db.row(s.db.ids_for_uids(s.second, &[2])?[0])?.unwrap();
    let other_link = MailSource::capture(&s.db, &other)?;
    assert!(!source.same_sender(&other_link) && !source.referenced_by(&other_link, &other.refs));
    let workflow = Workflow { source: Some(source), assignment: Assignment::Waiting("Ann".into()), ..Default::default() };
    let edit = TaskEdit { title: Some("Review proposal".into()), ..Default::default() };
    cal::save_tasks(&g.paths, &g.cfg(), &[TaskAction::Create(list.task_list_id(), edit, workflow)])?;
    g.tasks_changed();
    let p = pane(&s);
    go(&s, ids[0]);
    s.wait(|| p.ui.get_tasks().row_count() == 1);
    assert_eq!(p.ui.get_tasks().row_data(0).unwrap().status, "Waiting for Ann");
    go(&s, ids[1]);
    s.wait(|| p.ui.get_tasks().row_data(0).is_some_and(|t| t.reply));
    assert_eq!(p.ui.get_tasks().row_data(0).unwrap().title, "Review proposal");
    s.shot(&g.main_window(), "reply-follow-up");
    s.click(&g.main_window(), "Review Task");
    s.window::<crate::ui::tasks::TasksWindow>();
    assert!(!cal::task_items(&s.db, &[list])?[0].finished());
    g.task_from_message(&s.db.row(ids[1])?.unwrap());
    let q = s.window::<crate::ui::tasks::CaptureWindow>();
    let e = q.global::<crate::ui::tasks::TaskEditor>();
    assert!(!e.get_form().suggested_deadline.is_empty());
    assert!(e.get_form().deadline.unset);
    e.invoke_suggest_deadline();
    assert!(!e.get_form().deadline.unset);
    e.invoke_cancel();
    Ok(())
}

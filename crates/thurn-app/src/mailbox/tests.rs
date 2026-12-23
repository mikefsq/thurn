use super::bulk::{BATCH, Change, Selection};
use crate::{accounts, actions::Target, compose::Priority, headless::Session, store::{self, FlagColor, Mark, Row}};

/// Session with a running local Maildir holding `count` messages.
fn local(count: usize) -> anyhow::Result<(Session, String, i64, Vec<Row>)> {
    let s = Session::new(0)?;
    let root = s.dir.path().join("local-mail");
    let cfg = accounts::create_local(&s.app.paths, "Local", &root)?;
    let account = cfg.local[0].name.clone();
    for i in 0..count {
        let mail = format!("From: sender@example.org\r\nMessage-ID: <{i}@example.org>\r\nSubject: Test {i}\r\n\r\nBody");
        std::fs::write(root.join(format!("new/{i}")), mail)?;
    }
    s.app.cfg.replace(cfg.into());
    s.app.reload_sync(None);
    s.wait(|| !s.app.engine.applying.get()
        && s.db.folder_named(&account, "INBOX").unwrap().is_some_and(|f| s.db.list(&[f]).unwrap().len() == count));
    let inbox = s.db.folder_named(&account, "INBOX")?.unwrap();
    s.wait(|| s.app.account_of(inbox).is_some());
    let rows = s.db.list(&[inbox])?;
    Ok((s, account, inbox, rows))
}

#[test]
fn undo_restores_moved_rows() -> anyhow::Result<()> {
    let (s, _, inbox, rows) = local(2)?;
    let mut ids: Vec<_> = rows.iter().map(|r| r.id).collect();
    s.app.act_on(rows, Target::Trash);
    assert_eq!(*s.ui.hidden.borrow(), ids);
    assert_eq!(*s.ui.closed.borrow(), ids);
    assert_eq!(s.ui.undo.get(), 2);
    s.wait(|| s.db.list(&[inbox]).unwrap().is_empty());
    s.app.undo_last();
    assert_eq!(s.ui.undo.get(), 0);
    s.wait(|| s.db.list(&[inbox]).unwrap().len() == 2);
    let mut back: Vec<_> = s.db.list(&[inbox])?.iter().map(|r| r.id).collect();
    ids.sort_unstable();
    back.sort_unstable();
    assert_eq!(back, ids);
    Ok(())
}

#[test]
fn deleting_from_trash_asks_first() -> anyhow::Result<()> {
    let (s, account, inbox, rows) = local(1)?;
    s.app.act_on(rows, Target::Trash);
    s.wait(|| s.db.list(&[inbox]).unwrap().is_empty());
    let trash = s.db.special_folder(&account, "trash")?.unwrap().0;
    s.app.reload_folders();
    s.wait(|| s.app.account_of(trash).is_some());
    let rows = s.db.list(&[trash])?;
    s.app.act_rows(rows, Target::Trash);
    let (title, delete) = s.ui.questions.borrow_mut().pop().unwrap();
    assert_eq!(title, "Permanently delete “Test 0”?");
    assert_eq!(s.db.list(&[trash])?.len(), 1);
    delete();
    s.wait(|| s.db.list(&[trash]).unwrap().is_empty());
    assert_eq!(s.ui.undo.get(), 0);
    Ok(())
}

#[test]
fn bulk_changes_cover_every_batch() -> anyhow::Result<()> {
    let n = 2 * BATCH + 1;
    let (s, _, inbox, rows) = local(n)?;
    let run = |change| {
        let messages = rows.iter().map(|r| (r.id, inbox)).collect();
        s.ui.statuses.borrow_mut().clear();
        s.app.start_batches(Selection { messages, common_flags: 0, all_tagged: false }, change);
        s.wait(|| s.ui.statuses.borrow().iter().any(|(text, _)| *text == format!("Processed {n} messages")));
    };
    run(Change::Mark(Mark::Flag(Some(FlagColor::Purple))));
    run(Change::Mark(Mark::Priority(Some(Priority::High))));
    let flagged = |r: &Row| r.flags & store::FLAGGED != 0 && r.flag_color == FlagColor::Purple && r.priority == Priority::High;
    s.wait(|| s.db.list(&[inbox]).unwrap().iter().all(flagged));
    run(Change::Move(Target::Archive));
    assert_eq!(s.ui.undo.get(), n);
    assert!(s.db.list(&[inbox])?.is_empty());
    s.app.undo_last();
    s.wait(|| s.db.list(&[inbox]).unwrap().len() == n);
    Ok(())
}

#[test]
fn unsaved_flags_are_reported() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let row = s.db.row(1)?.unwrap();
    s.app.set_flags(vec![row.clone()], store::FLAGGED, true);
    assert_eq!(s.app.pending_flags.get(), 1);
    assert_ne!(s.ui.rows.borrow()[0].flags & store::FLAGGED, 0);
    s.wait(|| s.app.pending_flags.get() == 0);
    assert_ne!(s.db.row(1)?.unwrap().flags & store::FLAGGED, 0);
    assert_eq!(s.ui.failed_flags.get(), 0);
    s.app.engine.current.take().unwrap().stop();
    s.app.set_flags(vec![row], store::FLAGGED, false);
    s.app.set_flags(vec![s.db.row(1)?.unwrap()], store::FLAGGED, false);
    s.wait(|| s.app.pending_flags.get() == 0);
    assert_eq!(s.ui.failed_flags.get(), 1);
    assert!(s.ui.statuses.borrow().last().unwrap().1);
    Ok(())
}

#[test]
fn offline_server_mail_stays_put() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    s.app.act_on(vec![s.db.row(1)?.unwrap()], Target::Folder("Other".into()));
    assert!(s.ui.hidden.borrow().is_empty() && s.app.last_act.borrow().is_none());
    assert_eq!(s.ui.statuses.borrow()[0].0, "Offline · Moving server mail requires a connection");
    Ok(())
}

#[test]
fn undo_expires() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    s.db.upsert_folder("first", "Archive", None, Some("archive"), true)?;
    s.hold_commands();
    s.app.finish_move(vec![s.db.row(1)?.unwrap()], Target::Archive);
    assert_eq!(s.ui.undo.get(), 1);
    assert_eq!(s.app.engine.pending.borrow().len(), 1);
    s.app.expire_undo();
    assert!(s.app.last_act.borrow().is_some());
    let past = std::time::Instant::now() - super::changes::UNDO_TIME - std::time::Duration::from_secs(1);
    s.app.last_act.borrow_mut().as_mut().unwrap().1 = past;
    s.app.expire_undo();
    assert!(s.app.last_act.borrow().is_none());
    assert_eq!(s.ui.undo.get(), 0);
    Ok(())
}

#[test]
fn alerts_cover_only_new_mail() -> anyhow::Result<()> {
    let s = Session::new(3)?;
    std::sync::Arc::make_mut(&mut s.app.cfg.borrow_mut()).view.notify = true;
    let now = jiff::Timestamp::now().as_second();
    s.app.notified_upto.set(3);
    s.app.send_mail_notification();
    assert!(s.ui.alerts.borrow().is_empty());
    let raw = b"From: Ann <ann@example.org>\r\nSubject: Hello\r\n\r\n";
    s.db.insert_headers(s.inbox, &[store::parse_header(4, raw, Some(now + 60), 50, 0)])?;
    s.app.send_mail_notification();
    s.app.send_mail_notification();
    let alerts = s.ui.alerts.borrow();
    assert_eq!(alerts.len(), 1);
    assert_eq!((alerts[0].0, alerts[0].2.as_str()), (4, "Hello"));
    Ok(())
}

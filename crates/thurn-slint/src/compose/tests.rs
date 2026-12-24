use super::{*, delivery::{SUBMIT, SUBMITTED, UNLOCK}, window::SendState};
use crate::{testing::Session, ui::{compose as area, dialogs::MessageDialog}};
use slint::{ComponentHandle, Model, platform::Key};
use std::{path::PathBuf, sync::mpsc::channel, time::Instant};
use thurn_mail::{send::EditorCopy, sharing::{Accounts, Mode, Rule}};

const STORAGE: &str = r#"{"enabled":true,"endpoint":"https://storage.googleapis.com","bucket":"bucket","access_key":"offline","region":"auto","threshold_mb":1,"days":2}"#;

fn last(s: &Session) -> Rc<Compose> { s.gui.compose.composers.borrow().last().unwrap().clone() }

fn mailto(s: &Session, link: &str) -> Rc<Compose> {
    s.gui.open_mailto(link);
    s.settle();
    last(s)
}

fn write(s: &Session, c: &Compose, text: &str) {
    c.editor.act("set", text);
    s.settle();
}

/// Answer the open question.
#[track_caller]
fn answer(s: &Session, button: &str) {
    let question = s.window::<MessageDialog>();
    s.click(&question, button);
}

#[track_caller]
fn state(s: &Session, c: &Compose, state: SendState) { s.wait(|| c.state.get() == state); }

fn pick_format(s: &Session, c: &Rc<Compose>, format: i32) {
    c.ui.set_format(format);
    c.ui.invoke_format_picked();
    s.settle();
}

fn undo_delay(s: &Session, seconds: Option<u64>) {
    std::sync::Arc::make_mut(&mut s.gui.cfg.borrow_mut()).compose.undo_send_seconds = seconds.map(|n| n as _);
}

fn due(s: &Session) { s.gui.flush_sends(Instant::now() + s.gui.cfg().compose.undo_delay()); s.settle(); }

#[test]
fn unlock_queues_one_validated_draft() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Original");
    let (tx, rx) = channel();
    UNLOCK.set(Some(rx));
    c.send();
    state(&s, &c, SendState::Unlocking);
    s.key(&c.ui, Key::Return, &[Key::Control]);
    c.send();
    c.save_draft();
    c.frame.ask_close();
    assert!(c.busy() && c.ui.get_busy() && c.frame.is_open());
    assert!(c.ui.get_status().contains("Waiting for GnuPG"));
    c.ui.set_to("other@example.org".into());
    tx.send(Ok(()))?;
    state(&s, &c, SendState::Queued);
    assert!(!c.ui.window().is_visible());
    assert_eq!(s.gui.outbox.pending.borrow()[0].draft.to[0].email, "test@example.org");
    assert!(!s.gui.queue_send(c.collect(), c.clone()));
    let id = s.gui.outbox.pending.borrow()[0].id;
    s.gui.undo_send(id);
    assert!(c.ui.window().is_visible() && !c.ui.get_busy());
    assert_eq!(c.ui.get_status(), "Not sent. Change what you like and send again.");

    for cancel in [true, false] {
        let (tx, rx) = channel();
        UNLOCK.set(Some(rx));
        c.send();
        state(&s, &c, SendState::Unlocking);
        if cancel { tx.send(Err("Canceled".into()))?; }
        drop(tx);
        state(&s, &c, SendState::Editing);
        assert!(c.ui.get_status().contains(if cancel { "Canceled" } else { "stopped" }) && c.ui.get_status_error());
        assert!(s.gui.outbox.pending.borrow().is_empty());
    }

    write(&s, &c, "See the attached file.");
    c.send();
    c.send();
    answer(&s, "Cancel");
    state(&s, &c, SendState::Editing);
    c.send();
    answer(&s, "Send Anyway");
    state(&s, &c, SendState::Queued);
    s.gui.network.set_online(false);
    due(&s);
    assert!(c.state.get() == SendState::Editing && c.ui.window().is_visible());
    assert_eq!(c.ui.get_status(), "Offline · Save this draft or use Send Later");

    write(&s, &c, "Hello");
    s.gui.network.set_online(true);
    for save in [false, true] {
        let (tx, rx) = channel();
        SUBMIT.set(Some(rx));
        if save { c.save_draft() } else { c.send(); state(&s, &c, SendState::Queued); due(&s); }
        assert_eq!(c.state.get(), SendState::Submitting);
        c.send();
        if save { tx.send(Err("Failed".into()))?; }
        drop(tx);
        state(&s, &c, SendState::Editing);
        assert!(s.gui.outbox.pending.borrow().is_empty() && !c.ui.get_busy());
    }
    undo_delay(&s, Some(0));
    let (tx, rx) = channel();
    SUBMIT.set(Some(rx));
    c.send();
    state(&s, &c, SendState::Submitting);
    tx.send(Err("Test failure".into()))?;
    state(&s, &c, SendState::Editing);
    Ok(())
}

#[test]
fn an_unconfirmed_send_is_reviewed_first() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Copy");
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"Subject: Copy\r\nMessage-ID: <attempt@example.org>\r\n\r\nHello";
    s.db.insert_headers(sent, &[thurn_store::store::parse_header(1, raw, Some(1), 50, 0)])?;
    s.db.store_body(sent, 1, raw)?;
    for (id, button, go) in [("attempt@example.org", "View Sent Copy", false), ("missing@example.org", "Keep Editing", false), ("missing@example.org", "Send Another Copy", true)] {
        let result = Rc::new(RefCell::new(None));
        let (c2, g, out) = (c.clone(), s.gui.clone(), result.clone());
        c.set_state(SendState::Confirming);
        runtime::spawn(async move {
            let d = c2.collect();
            out.replace(Some(c2.review_retry(&g, &d, id).await));
        });
        answer(&s, button);
        s.wait(|| result.borrow().is_some());
        assert_eq!(result.take(), Some(go));
        assert_eq!(c.state.get(), if go { SendState::Confirming } else { SendState::Editing });
    }
    Ok(())
}

#[test]
fn staggered_sends_are_undone_alone() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    for first in [true, false] {
        let [a, b] = ["alice", "bob"].map(|who| {
            let c = mailto(&s, &format!("mailto:{who}@example.org?subject=Same"));
            c.send();
            state(&s, &c, SendState::Queued);
            c
        });
        let id = s.gui.outbox.pending.borrow()[usize::from(!first)].id;
        s.gui.undo_send(id);
        s.gui.undo_send(id);
        let (held, sending, who) = if first { (a, b, "bob") } else { (b, a, "alice") };
        assert!(held.ui.window().is_visible() && sending.state.get() == SendState::Queued);
        let (tx, rx) = channel();
        s.gui.network.set_online(true);
        SUBMIT.set(Some(rx));
        due(&s);
        assert_eq!(SUBMITTED.take(), [format!("{who}@example.org")]);
        tx.send(Ok("Sent".into()))?;
        s.wait(|| !sending.frame.is_open());
        held.done();
        assert!(s.gui.compose.composers.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn reply_controls_preserve_edits() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let raw = b"From: sender@example.org\r\nTo: first@example.org, peer@example.org\r\nSubject: Hello\r\n\r\nbody";
    let draft = Draft::reply(&s.gui.cfg(), "first", None, raw, ReplyKind::All)?;
    let original = OriginalMessage { account: "first".into(), folder_role: None, raw: raw.to_vec() };
    let c = Compose::open(&s.gui, draft, Some(Response { original, quote: None }), Some(ReplyKind::All)).unwrap();
    s.settle();
    assert_eq!(c.frame.title(), "Reply All — first — thurn");
    assert_eq!(c.ui.get_audience(), "Reply All · 2 recipients");
    s.shot(&c.ui, "reply-all");
    c.ui.set_to("edit@example.org".into());
    s.settle();
    assert!(c.ui.get_audience().contains("changed"));
    s.click(&c.ui, "Reply to Sender Only");
    answer(&s, "Cancel");
    assert_eq!(c.ui.get_to(), "edit@example.org");
    c.ui.set_bcc("private@example.org".into());
    s.settle();
    assert!(c.ui.get_show_bcc());
    s.click(&c.ui, "Reply to Sender Only");
    answer(&s, "Replace Recipients");
    assert_eq!(c.frame.title(), "Reply — first — thurn");
    assert_eq!(c.ui.get_bcc(), "private@example.org");
    assert!(c.ui.get_to().contains("sender@example.org") && c.ui.get_cc().is_empty());
    assert_eq!(c.ui.get_toggle_text(), "Reply All");

    write(&s, &c, "Hello");
    pick_format(&s, &c, 1);
    let rich = c.ui.global::<area::RichText>();
    rich.invoke_act("select-all".into(), "".into());
    rich.invoke_act("bold".into(), "on".into());
    s.settle();
    s.shot(&c.ui, "rich");
    pick_format(&s, &c, 0);
    answer(&s, "Cancel");
    assert_eq!(c.ui.get_format(), 1);
    assert!(rich.get_state().rich && rich.get_state().selected && c.collect().html.unwrap().contains("<b>Hello</b>"));
    pick_format(&s, &c, 0);
    answer(&s, "Use Plain Text");
    assert!(c.ui.get_format() == 0 && c.collect().html.is_none());
    Ok(())
}

#[test]
fn a_changed_message_asks_before_it_closes() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let c = mailto(&s, "mailto:test@example.org");
    c.ui.set_subject("Keep this draft".into());
    c.frame.ask_close();
    answer(&s, "Keep Writing");
    state(&s, &c, SendState::Editing);
    assert!(c.frame.is_open());
    c.frame.ask_close();
    answer(&s, "Discard");
    assert!(s.gui.compose.composers.borrow().is_empty() && !c.frame.is_open());
    assert_eq!(s.gui.engine.closed_composers.get(), 0);
    let editor = Rc::downgrade(&c);
    drop(c);
    s.wait(|| s.gui.engine.closed_composers.get() == 1);
    assert!(editor.upgrade().is_none());
    // An unchanged message closes at once, also with Cancel.
    let c = mailto(&s, "mailto:test@example.org");
    s.click(&c.ui, "Cancel");
    assert!(!c.frame.is_open());
    Ok(())
}

#[test]
fn a_narrow_window_keeps_every_action_under_more() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let c = mailto(&s, "mailto:test@example.org");
    c.ui.window().set_size(slint::LogicalSize::new(600., 500.));
    s.settle();
    s.click(&c.ui, "More");
    s.shot(&c.ui, "more");
    s.click(&c.ui, "Send Later…");
    s.window::<area::SendLaterDialog>().window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
    s.settle();
    s.click(&c.ui, "More");
    s.click(&c.ui, "Cancel");
    assert!(!c.frame.is_open());
    Ok(())
}

fn uploaded(s: &Session) -> area::StoredPicker {
    let picker = s.window::<area::StoredPicker>();
    s.wait(|| !picker.get_loading());
    assert!(picker.get_ready(), "{}", picker.get_status());
    assert!(picker.get_rows().iter().any(|r| r.checked), "{}", picker.get_status());
    picker
}

fn include(s: &Session, picker: &area::StoredPicker) {
    s.click(picker, "Insert Link");
    s.wait(|| !picker.get_loading());
    assert!(s.gui.frames.find::<area::StoredPicker>().is_none(), "{}", picker.get_status());
}

#[test]
fn share_file_picker_uploads_manages_and_reuses_links() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let (_, bucket) = crate::testing::storage(&s)?;
    let file = s.dir.path().join("Résumé & budget.xlsx");
    std::fs::write(&file, thurn_mail::sharing::testing::BYTES)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Files");
    crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file]));
    c.share_local();
    let picker = uploaded(&s);
    let row = || picker.get_rows().row_data(0).unwrap();
    assert!(row().checked && !row().active);
    s.shot(&picker, "share-picker");
    s.click(&picker, "Actions for Résumé & budget.xlsx");
    s.shot(&picker, "share-picker-menu");
    s.click(&picker, "New Link");
    s.click(&s.window::<crate::ui::dialogs::LinkDialog>(), "Create & Copy Link");
    s.wait(|| picker.get_ready());
    assert!(row().checked && row().active);
    let url = crate::clipboard::text();
    assert!(url.contains("X-Amz-Signature="));
    s.click(&picker, "Actions for Résumé & budget.xlsx");
    s.click(&picker, "Copy Link");
    s.wait(|| picker.get_ready());
    assert_eq!(crate::clipboard::text(), url);
    include(&s, &picker);
    assert_eq!(bucket.lock().unwrap().copies, 1);
    assert_eq!(c.collect().shared.len(), 1);
    c.share_stored();
    let stored = s.window::<area::StoredPicker>();
    s.wait(|| stored.get_ready());
    assert!(!stored.get_rows().row_data(0).unwrap().checked);
    s.click(&stored, "Actions for Résumé & budget.xlsx");
    s.click(&stored, "Expire Link");
    answer(&s, "Revoke");
    s.wait(|| stored.get_ready());
    assert_eq!(stored.get_rows().row_data(0).unwrap().status, "Revoked");
    s.click(&stored, "Actions for Résumé & budget.xlsx");
    s.click(&stored, "Delete File");
    answer(&s, "Delete");
    s.wait(|| stored.get_ready());
    assert_eq!(stored.get_rows().row_count(), 0);
    assert!(bucket.lock().unwrap().data.is_empty());
    Ok(())
}

#[test]
fn cancelling_share_leaves_the_original_attachment() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let (storage, bucket) = crate::testing::storage(&s)?;
    Accounts::set_rule(&s.gui.paths, "first", Rule { storage: storage.id, mode: Mode::Manual, ..Rule::off() })?;
    let c = mailto(&s, "mailto:test@example.org?subject=Files");
    let file = s.dir.path().join("original.pdf");
    std::fs::write(&file, "original")?;
    c.add_files(vec![file.clone()]);
    c.share_file(0);
    let picker = s.gui.frames.find::<area::StoredPicker>().unwrap();
    assert!(picker.get_uploading());
    picker.invoke_cancel_upload();
    s.wait(|| !picker.get_loading());
    assert_eq!(picker.get_status(), "Upload cancelled.");
    assert_eq!(bucket.lock().unwrap().uploads, 0);
    assert_eq!(c.collect().attachments, [file]);
    assert!(c.collect().shared.is_empty());
    Ok(())
}

#[test]
fn large_attachments_become_links() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let root = &s.gui.paths.data_dir;
    let (_, bucket) = crate::testing::storage(&s)?;
    let (small, big) = (root.join("small.txt"), root.join("large.pdf"));
    std::fs::write(&small, "Text")?;
    std::fs::File::create(&big)?.set_len(1_000_000)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Links");
    c.share_stored();
    let picker = s.window::<area::StoredPicker>();
    assert_eq!(picker.get_heading(), "Share File — Storage");
    picker.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
    s.settle();
    c.add_files(vec![small.clone(), big.clone(), root.join("gone")]);
    let picker = uploaded(&s);
    assert_eq!(picker.get_rows().row_data(0).unwrap().status, "Unshared");
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    assert!(c.collect().shared.is_empty());
    include(&s, &picker);
    assert_eq!(bucket.lock().unwrap().copies, 1);
    assert!(c.collect().shared[0].has_link());
    assert_eq!(c.collect().attachments, [small]);
    assert_eq!(c.collect().shared[0].name(), "large.pdf");
    s.shot(&c.ui, "links");
    s.click(&c.ui, "Share as Link");
    let picker = uploaded(&s);
    assert_eq!(picker.get_rows().iter().filter(|r| r.checked).count(), 1);
    include(&s, &picker);
    assert_eq!(c.collect().shared.len(), 2);
    std::fs::remove_file(big)?;
    c.send();
    state(&s, &c, SendState::Queued);
    let id = s.gui.outbox.pending.borrow()[0].id;
    s.gui.undo_send(id);
    assert!(c.collect().attachments.is_empty() && c.collect().shared.len() == 2);
    Ok(())
}

#[test]
fn a_new_sender_does_not_redirect_shared_files() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let paths = &s.gui.paths;
    crate::testing::storage(&s)?;
    let rule = Rule { mode: Mode::Manual, allow_switch: true, ..Accounts::load(paths)?.rule("first") };
    Accounts::set_rule(paths, "first", rule)?;
    Accounts::set_rule(paths, "second", Rule::off())?;
    let c = Compose::open(&s.gui, Draft::new(&s.gui.cfg(), "first")?, None, None).unwrap();
    let big = paths.data_dir.join("big.pdf");
    std::fs::File::create(&big)?.set_len(1_100_000)?;
    c.add_files(vec![big]);
    assert!(!c.busy() && c.collect().shared.is_empty());
    c.share_file(0);
    let picker = uploaded(&s);
    assert_eq!(c.collect().attachments.len(), 1);
    include(&s, &picker);
    assert_eq!(c.collect().shared.len(), 1);
    let other = c.identities.iter().position(|(name, _)| name == "second").unwrap() as i32;
    let pick = |i| { c.ui.set_sender(i); c.ui.invoke_sender_picked(); s.settle(); };
    pick(other);
    assert!(c.account() == "first" && c.ui.get_sender() != other && c.ui.get_status_error());
    c.unshare_file(0);
    assert_eq!(c.collect().attachments.len(), 1);
    pick(other);
    assert!(c.collect().account == "second" && c.ui.get_storage().is_empty());
    assert_eq!(c.frame.title(), "New Message — second — thurn");
    // The last entry takes any address.
    pick(c.identities.len() as i32);
    c.ui.set_from_other("Desk <desk@example.net>".into());
    assert_eq!(c.collect().from.email, "desk@example.net");
    Ok(())
}

#[test]
fn storage_added_while_composing_shows_in_share_menu() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let paths = &s.gui.paths;
    let c = Compose::open(&s.gui, Draft::new(&s.gui.cfg(), "first")?, None, None).unwrap();
    assert!(c.ui.get_storage().is_empty());
    std::fs::write(paths.data_dir.join("file-sharing.json"), STORAGE)?;
    Accounts::migrate(paths)?;
    let rule = Rule { mode: Mode::Ask, ..Accounts::load(paths)?.rule("first") };
    Accounts::set_rule(paths, "first", rule)?;
    c.show_files();
    assert!(!c.ui.get_storage().is_empty());
    Ok(())
}

#[test]
fn damaged_storage_settings_allow_a_normal_attachment() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    std::fs::write(s.gui.paths.data_dir.join("file-sharing.json"), b"{")?;
    let path = s.gui.paths.data_dir.join("small.txt");
    std::fs::write(&path, "fixture")?;
    let c = Compose::open(&s.gui, Draft::new(&s.gui.cfg(), "first")?, None, None).unwrap();
    for (button, files) in [("Cancel", vec![]), ("Attach Normally", vec![path.clone()])] {
        c.add_files(vec![path.clone()]);
        answer(&s, button);
        state(&s, &c, SendState::Editing);
        assert_eq!(c.collect().attachments, files);
    }
    assert_eq!(c.ui.get_attachments().row_data(0).unwrap().name, "small.txt");
    s.click(&c.ui, "Remove");
    assert!(c.collect().attachments.is_empty());
    Ok(())
}

#[test]
fn dropped_files_ask_before_upload_in_rich_text() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let (mut account, bucket) = crate::testing::storage(&s)?;
    // The default service shares automatically. The one chosen here must ask.
    account.id = "9340b7cf-3763-4108-80a8-c9527bd0adcb".into();
    account.name = "Ask storage".into();
    account.prefix = "ask".into();
    account.threshold_mb = 1;
    account.sharing = Some(thurn_mail::sharing::StoragePolicy { mode: Mode::Ask, ..Default::default() });
    Accounts::save(&s.gui.paths, account.clone(), "synthetic")?;
    let c = mailto(&s, "mailto:test@example.org?subject=Drop");
    assert_eq!(Accounts::load(&s.gui.paths)?.rule("first").mode, Mode::Automatic);
    let index = c.storages.borrow().iter().position(|id| id == &account.id).unwrap();
    c.use_storage(index as i32);
    pick_format(&s, &c, 1);
    let small = s.dir.path().join("small.txt");
    let large = s.dir.path().join("large.pdf");
    std::fs::write(&small, "text")?;
    std::fs::File::create(&large)?.set_len(1_000_000)?;
    c.drop_files(vec![large.clone()]);
    let question = s.window::<MessageDialog>();
    assert!(question.get_detail().contains("Ask storage"));
    question.window().dispatch_event(slint::platform::WindowEvent::CloseRequested);
    state(&s, &c, SendState::Editing);
    assert!(c.collect().attachments.is_empty());
    c.drop_files(vec![small.clone(), large.clone()]);
    answer(&s, "No");
    state(&s, &c, SendState::Editing);
    assert_eq!(c.collect().attachments, [small, large]);
    assert!(c.collect().shared.is_empty());
    assert!(s.gui.frames.find::<area::StoredPicker>().is_none());
    assert_eq!(bucket.lock().unwrap().uploads, 0);
    Ok(())
}

#[test]
fn mixed_drop_shares_only_the_large_files() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let (mut account, bucket) = crate::testing::storage(&s)?;
    account.include_sha256 = false;
    Accounts::save(&s.gui.paths, account, "synthetic")?;
    let paths = &s.gui.paths;
    Accounts::set_rule(paths, "first", Rule { mode: Mode::Ask, ..Accounts::load(paths)?.rule("first") })?;
    let c = mailto(&s, "mailto:test@example.org?subject=Files");
    let small = s.dir.path().join("small.txt");
    let first = s.dir.path().join("large.pdf");
    let second = s.dir.path().join("archive.zip");
    std::fs::write(&small, "text")?;
    std::fs::File::create(&first)?.set_len(1_000_000)?;
    std::fs::File::create(&second)?.set_len(1_000_001)?;
    c.drop_files(vec![first, small.clone(), second]);
    let question = s.window::<MessageDialog>();
    assert_eq!(question.get_heading(), "Send links instead?");
    assert_eq!(bucket.lock().unwrap().uploads, 0);
    s.click(&question, "Yes");
    let picker = uploaded(&s);
    assert_eq!(picker.get_selected_count(), 2);
    assert_eq!(bucket.lock().unwrap().uploads, 2);
    assert_eq!(bucket.lock().unwrap().copies, 0);
    assert_eq!(c.collect().attachments, [small]);
    assert!(c.collect().shared.is_empty());
    s.click(&picker, "Insert Links");
    s.wait(|| !picker.get_loading());
    assert_eq!(c.collect().shared.len(), 2);
    assert_eq!(c.collect().body.matches("Download File").count(), 2);
    pick_format(&s, &c, 1);
    let buttons = c.ui.global::<area::RichText>().get_state().downloads;
    assert_eq!(buttons.row_count(), 2);
    assert!(buttons.iter().all(|b| b.block.lines().count() == 3 && b.block.ends_with("Download File")));
    c.collect().check()?;
    Ok(())
}

#[test]
fn file_dialog_returns_to_an_editable_message() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    crate::testing::storage(&s)?;
    let file = s.dir.path().join("sample.txt");
    std::fs::write(&file, "sample")?;
    for rich in [false, true] {
        for share in [true, false] {
            let c = mailto(&s, "mailto:test@example.org?subject=Files");
            pick_format(&s, &c, i32::from(rich));
            // A new message starts in To. Inserting from the toolbar must hand
            // typing to the body even if it has never had focus.
            c.ui.invoke_focus_to();
            s.settle();
            crate::files::ANSWERS.with_borrow_mut(|a| a.push_back(vec![file.clone()]));
            if share {
                c.ui.invoke_share_local();
                include(&s, &uploaded(&s));
            } else {
                s.click(&c.ui, "Attach…");
                s.wait(|| !c.collect().attachments.is_empty());
            }
            assert!(!c.frame.blocked() && !c.busy());
            let body = c.collect().body;
            s.key(&c.ui, "B", &[]);
            assert_ne!(c.collect().body, body, "no typing after insert, rich={rich}, share={share}");
            assert!(c.collect().body.contains('B'));
            s.click(&c.ui, "Message text");
            s.key(&c.ui, "z", &[]);
            assert!(c.collect().body.contains('z'), "no click/typing after insert, rich={rich}, share={share}");
            c.collect().check()?;
            c.done();
        }
    }
    Ok(())
}

#[test]
fn rich_shared_file_button_opens_only_the_included_link() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    crate::testing::storage(&s)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Driver");
    pick_format(&s, &c, 1);
    write(&s, &c, "Please review the attached driver.\nThanks!");
    c.editor.place_cursor(1);
    let path = s.dir.path().join("qhyccd.dll");
    std::fs::File::create(&path)?.set_len(6_025_728)?;
    c.drop_files(vec![path]);
    include(&s, &uploaded(&s));
    s.shot(&c.ui, "shared-card");
    let d = c.collect();
    let block = d.shared[0].draft_block();
    assert!(d.body.contains(&format!("Please review the attached driver.\n{block}\nThanks!")));
    let buttons = || c.ui.global::<area::RichText>().get_state().downloads;
    assert_eq!(buttons().row_count(), 1);
    let button = buttons().row_data(0).unwrap();
    assert_eq!(button.block, block.as_str());
    assert!(button.width > 90. && button.height >= 33.);
    assert!(!d.html.as_ref().unwrap().contains("X-Amz-"));
    // The test browser always fails. The real button must reach the web opener.
    s.click(&c.ui, "Download File");
    s.wait(|| s.gui.frames.find::<MessageDialog>().is_some_and(|d| d.get_heading() == "Could not open link"));
    answer(&s, "Close");
    pick_format(&s, &c, 0);
    assert_eq!(buttons().row_count(), 0);
    assert_eq!(c.collect().body, d.body);
    c.unshare_file(0);
    pick_format(&s, &c, 1);
    write(&s, &c, &block);
    assert_eq!(buttons().row_count(), 0);
    Ok(())
}

#[test]
fn shared_files_keep_their_line_in_the_text() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let paths = &s.gui.paths;
    crate::testing::storage(&s)?;
    let rule = Rule { mode: Mode::Ask, ..Accounts::load(paths)?.rule("first") };
    Accounts::set_rule(paths, "first", rule)?;
    let path = paths.data_dir.join("Résumé & budget.xlsx");
    std::fs::File::create(&path)?.set_len(1_000_001)?;
    let mut draft = Draft::new(&s.gui.cfg(), "first")?;
    draft.to = thurn_mail::compose::parse_addrs("friend@example.org");
    draft.body = "Above\nBelow".into();
    let c = Compose::open(&s.gui, draft, None, None).unwrap();
    c.drop_files(vec![path]);
    let question = s.window::<MessageDialog>();
    assert_eq!(question.get_heading(), "Send a link instead?");
    assert!(question.get_detail().contains("Résumé & budget.xlsx"));
    assert_eq!(c.state.get(), SendState::Confirming);
    s.shot(&question, "share-question");
    s.click(&question, "Yes");
    state(&s, &c, SendState::Editing);
    include(&s, &uploaded(&s));
    let block = c.collect().shared[0].draft_block();
    assert!(block.starts_with("Shared file: Résumé & budget.xlsx (1.0 MiB)\nDownload available until: "));
    assert!(block.contains("\nDownload File\nSHA-256: "));
    assert!(!block.contains("X-Amz-"));
    assert_eq!(c.collect().body.matches(&block).count(), 1);
    for format in [1, 0, 1] {
        pick_format(&s, &c, format);
        let d = c.collect();
        d.check()?;
        assert!(d.body.contains(&format!("{block}\n")) && d.body.contains("Above") && d.body.contains("Below"), "{}", d.body);
        if format == 1 {
            assert!(d.html.as_ref().unwrap().contains("Résumé &amp; budget.xlsx"));
            let again = Compose::open(&s.gui, d, None, None).unwrap();
            again.collect().check()?;
            assert_eq!(again.collect().body.matches(&block).count(), 1);
            assert_eq!(again.ui.global::<area::RichText>().get_state().downloads.row_count(), 1);
            again.done();
        }
    }
    s.shot(&c.ui, "shared-line");
    c.unshare_file(0);
    let d = c.collect();
    assert!(d.shared.is_empty() && !d.body.contains(&block) && d.attachments.len() == 1);
    Ok(())
}

#[test]
fn headers_and_addresses() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let sent = s.db.upsert_folder("first", "Sent", None, Some("sent"), true)?;
    let raw = b"From: Incoming Only <incoming@example.org>\r\nTo: Alice <alice@example.org>, Bob <bob@example.org>\r\n\r\n";
    s.db.insert_headers(sent, &[thurn_store::store::parse_header(1, raw, Some(100), 200, 0)])?;
    let ready = s.gui.contacts.reload(&s.gui.paths);
    s.wait(|| ready.try_recv().is_ok());
    s.run("compose");
    let c = last(&s);
    assert_eq!(c.frame.title(), "New Message — first — thurn");
    // Focus starts in To. Only the newest text counts.
    for key in ["b", "o"] { s.key(&c.ui, key, &[]); }
    s.key(&c.ui, Key::Backspace, &[]);
    s.key(&c.ui, Key::Backspace, &[]);
    for key in ["a", "l"] { s.key(&c.ui, key, &[]); }
    let list = c.ui.global::<area::Addresses>();
    s.wait(|| list.get_labels().row_count() > 0);
    s.shot(&c.ui, "completion");
    s.key(&c.ui, Key::DownArrow, &[]);
    s.key(&c.ui, Key::Return, &[]);
    assert_eq!(c.ui.get_to(), "Alice <alice@example.org>, ");
    assert_eq!(list.get_labels().row_count(), 0);
    for key in ["b", "o"] { s.key(&c.ui, key, &[]); }
    s.wait(|| list.get_labels().row_count() == 1);
    s.key(&c.ui, Key::Escape, &[]);
    assert!(list.get_labels().row_count() == 0 && c.frame.is_open());
    s.click(&c.ui, "Bcc");
    assert!(c.ui.get_show_bcc());
    assert!(s.gui.state.borrow().compose_headers.contains(&"Bcc".to_owned()));
    s.run("compose");
    assert!(last(&s).ui.get_show_bcc(), "the choice is kept");
    Ok(())
}

#[test]
fn send_later_and_templates() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let c = mailto(&s, "mailto:test@example.org?subject=Weekly&body=Hello");
    s.click(&c.ui, "Send Later…");
    let later = s.window::<area::SendLaterDialog>();
    s.shot(&later, "send-later");
    assert!(later.get_can_send() && later.get_cancel_text().is_empty());
    later.set_day(area::Date { year: 2020, month: 1, day: 1 });
    s.settle();
    assert!(!later.get_can_send() && later.get_send_text() == "Choose a future time");
    let (tx, rx) = channel();
    SUBMIT.set(Some(rx));
    later.invoke_preset(0);
    state(&s, &c, SendState::Submitting);
    assert!(!later.window().is_visible());
    tx.send(Err("No Drafts".into()))?;
    state(&s, &c, SendState::Editing);

    let folder = s.db.upsert_folder("first", "Templates", None, Some("templates"), true)?;
    s.gui.set_folders(s.db.folders()?);
    c.save_template();
    assert_eq!(c.ui.get_status(), "Template saved.");
    c.done();
    // The server gives the message its UID.
    let raw = b"To: test@example.org\r\nSubject: Weekly\r\n\r\nHello";
    s.db.insert_headers(folder, &[thurn_store::store::parse_header(1, raw, Some(1), 50, 0)])?;
    s.db.store_body(folder, 1, raw)?;
    s.run("from-template");
    let pick = s.window::<area::TemplateDialog>();
    s.shot(&pick, "templates");
    assert_eq!(pick.get_templates().row_data(0).unwrap().subject, "Weekly");
    s.click(&pick, "Write");
    answer(&s, "Create Message");
    s.wait(|| !s.gui.compose.composers.borrow().is_empty());
    assert_eq!(last(&s).ui.get_subject(), "Weekly");
    Ok(())
}

#[test]
fn a_recovery_copy_survives_until_it_is_discarded() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let g = &s.gui;
    let c = mailto(&s, "mailto:receiver@example.org");
    c.ui.set_subject("Recovery test".into());
    c.ui.set_cc("half an addr".into());
    write(&s, &c, "First edit");
    c.checkpoint(false);
    write(&s, &c, "Final edit");
    c.send();
    c.state.set(SendState::Editing);
    s.wait(|| c.recovery.copy.borrow().is_some());
    c.checkpoint(true);
    s.wait(|| c.recovery.copy.borrow().is_some());
    let mut copy = EditorCopy::pending(&g.paths)?.pop().unwrap();
    let (draft, fields) = copy.open(&g.paths, &g.cfg())?;
    assert_eq!((draft.body.trim(), draft.subject.as_str()), ("Final edit", "Recovery test"));
    assert_eq!(fields.unwrap()[1], "half an addr");
    c.done();
    assert!(EditorCopy::pending(&g.paths)?.is_empty(), "closing removes only its own copy");

    let offer = || { let g = s.gui.clone(); runtime::spawn(async move { recovery::offer(&g).await }); };
    let mut draft = Draft::new(&g.cfg(), "first")?;
    draft.subject = "Left open".into();
    EditorCopy::default().save(&g.paths, draft.clone(), ["to@example.org".into(), "half".into(), String::new(), String::new()])?;
    offer();
    answer(&s, "Review Messages");
    s.wait(|| !g.compose.composers.borrow().is_empty());
    let c = last(&s);
    assert!(c.ui.get_subject() == "Left open" && c.ui.get_cc() == "half" && c.modified());
    c.done();

    draft.account = "removed".into();
    EditorCopy::default().save(&g.paths, draft, Default::default())?;
    for choice in ["Cancel", "Discard Copy"] {
        offer();
        answer(&s, "Review Messages");
        answer(&s, "Discard Copy…");
        answer(&s, choice);
        s.wait(|| EditorCopy::pending(&g.paths).unwrap().is_empty() == (choice == "Discard Copy"));
        s.settle();
        assert!(g.compose.composers.borrow().is_empty());
    }
    Ok(())
}

#[test]
fn commands_answer_the_selected_message() -> anyhow::Result<()> {
    let raw = b"From: Ann <ann@example.net>\r\nTo: first@example.org, bob@example.net\r\nSubject: Plan\r\nMessage-ID: <plan@example.net>\r\n\r\nMeet on Friday.";
    let s = Session::seeded("", |db, folder| {
        db.insert_headers(folder, &[thurn_store::store::parse_header(1, raw, Some(1), 50, thurn_store::store::SEEN)])?;
        db.store_body(folder, 1, raw)?;
        Ok(())
    })?;
    let row = s.db.row(s.db.uids_in(s.first)?[0].0)?.unwrap();
    for (mode, title, to, subject) in [
        ("reply", "Reply — first — thurn", "Ann <ann@example.net>", "Re: Plan"),
        ("reply-all", "Reply All — first — thurn", "Ann <ann@example.net>", "Re: Plan"),
        ("forward", "Forward — first — thurn", "", "Fwd: Plan"),
        ("forward-attached", "New Message — first — thurn", "", "Fwd: Plan"),
        ("edit-new", "New Message — first — thurn", "", "Plan"),
    ] {
        open_for(&s.gui, mode, row.clone(), None);
        s.wait(|| !s.gui.compose.composers.borrow().is_empty());
        let c = last(&s);
        assert_eq!((c.frame.title().as_str(), c.ui.get_subject().as_str()), (title, subject), "{mode}");
        if !to.is_empty() { assert_eq!(c.ui.get_to(), to); }
        if mode == "reply-all" { assert_eq!(c.ui.get_cc(), "bob@example.net"); }
        let d = c.collect();
        if mode == "forward-attached" { assert_eq!(d.carried.len(), 1); } else { assert!(d.body.contains("Meet on Friday."), "{mode}: {}", d.body); }
        c.done();
    }
    open_for(&s.gui, "reply", row, Some("Friday".into()));
    s.wait(|| !s.gui.compose.composers.borrow().is_empty());
    assert!(last(&s).collect().body.contains("> Friday\n"));
    Ok(())
}

#[test]
fn dropped_pictures_and_pasted_quotes() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let png = s.dir.path().join("sky.png");
    image::RgbaImage::from_pixel(40, 20, image::Rgba([40, 120, 220, 255])).save(&png)?;
    let c = mailto(&s, "mailto:test@example.org");
    c.drop_files(vec![png.clone()]);
    assert_eq!(c.collect().attachments, std::slice::from_ref(&png));
    pick_format(&s, &c, 1);
    let other: PathBuf = s.dir.path().join("note.txt");
    std::fs::write(&other, "x")?;
    c.drop_files(vec![png, other.clone()]);
    s.settle();
    let d = c.collect();
    assert_eq!((d.inline.len(), d.attachments.last()), (1, Some(&other)));
    for name in ["picture.png", "picture 2.png"] {
        c.carry("picture.png".into(), "image/png".into(), vec![0; 1500]);
        assert_eq!(c.ui.get_status(), format!("attached {name} (2 KB)"));
    }
    Ok(())
}

#[test]
#[ignore = "requires THURN_TEST_BLITZ_BIN, a built thurn"]
fn a_reply_quotes_cleaned_html() -> anyhow::Result<()> {
    let s = Session::new(1)?;
    let raw = concat!(
        "From: Sender <sender@example.net>\r\nTo: first@example.org\r\nSubject: Report\r\n",
        "MIME-Version: 1.0\r\nContent-Type: multipart/alternative; boundary=parts\r\n\r\n",
        "--parts\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nThis is the plain report for Tuesday.\r\n",
        "--parts\r\nContent-Type: text/html; charset=utf-8\r\n\r\n",
        "<style>.hidden{display:none}.important{font-weight:bold}</style><div class=hidden>Hidden preview</div>",
        "<h2>Summary</h2><p>This is the <span class=important>rich report</span> for <a href=\"https://example.org/report\">Tuesday</a>.</p>",
        "<script>hidden()</script><img src=\"https://example.org/track\">\r\n--parts--\r\n").as_bytes();
    let original = || OriginalMessage { account: "first".into(), folder_role: None, raw: raw.to_vec() };
    let open = |draft, kind| {
        let n = s.gui.compose.composers.borrow().len();
        source::respond(&s.gui, draft, original(), kind);
        s.wait(|| s.gui.compose.composers.borrow().len() > n);
        last(&s)
    };
    let c = open(Draft::reply(&s.gui.cfg(), "first", None, raw, ReplyKind::Sender)?, Some(ReplyKind::Sender));
    assert_eq!(c.ui.get_format(), 1);
    s.shot(&c.ui, "quote");
    for _ in 0..2 {
        let html = c.collect().html.unwrap();
        assert!(html.contains("<blockquote") && html.contains("<b>rich report</b>") && html.contains("href=\"https://example.org/report\""), "{html}");
        assert!(!html.contains("hidden()") && !html.contains("/track") && !html.contains("Hidden preview"));
        pick_format(&s, &c, 0);
        let d = c.collect();
        assert!(d.html.is_none() && d.body.contains("> This is the plain report"), "{}", d.body);
        pick_format(&s, &c, 1);
    }
    let c = open(Draft::forward(&s.gui.cfg(), "first", raw)?, None);
    let html = c.collect().html.unwrap();
    assert!(html.contains("Forwarded message") && html.contains("<b>rich report</b>") && !html.contains("<blockquote"), "{html}");
    Ok(())
}

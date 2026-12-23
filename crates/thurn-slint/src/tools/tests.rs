use super::*;
use crate::{files::ANSWERS, testing::{ElementHandle, ElementRoot, Session}, ui::{dialogs::{LinkDialog, MessageDialog, TextDialog}, tools::StoredFile}};
use slint::Model;
use std::{sync::{Arc, Mutex}, time::Duration};
use thurn_app::activity::Service;
use thurn_mail::{crypto::{KeyInfo, Protocol}, sharing::{Accounts, Settings, testing::{BYTES, Bucket, automatic, mock}}, sync::MailUpdate};

fn has(window: &impl ElementRoot, label: &str) -> bool { ElementHandle::find_by_accessible_label(window, label).next().is_some() }

fn enabled(window: &impl ElementRoot, label: &str) -> bool {
    ElementHandle::find_by_accessible_label(window, label).next().unwrap_or_else(|| panic!("no {label}")).accessible_enabled() == Some(true)
}

#[test]
fn shortcuts_are_listed_and_searchable() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    s.run("shortcuts");
    let w = s.window::<ShortcutsWindow>();
    s.shot(&w, "shortcuts");
    let labels = || w.get_rows().iter().map(|r| r.label.to_string()).filter(|l| !l.is_empty()).collect::<Vec<_>>();
    assert_eq!(labels().len(), shortcuts::SHORTCUTS.iter().map(|(_, g)| g.len()).sum::<usize>());
    let field = s.labelled(&w, "Search shortcuts by action or key");
    field.set_accessible_value("REPLY all");
    assert_eq!(labels(), ["Reply all"]);
    assert_eq!(w.get_rows().row_data(0).unwrap().group, "Messages");
    field.set_accessible_value("no-match-here");
    s.settle();
    assert!(has(&w, "No matching shortcuts"));
    s.shot(&w, "shortcuts-none");
    // The box has the focus, so keys go there and Escape clears it first.
    s.key(&w, slint::platform::Key::Escape, &[]);
    assert!(s.gui.frames.find::<ShortcutsWindow>().is_some());
    s.key(&w, slint::platform::Key::Escape, &[]);
    assert!(s.gui.frames.find::<ShortcutsWindow>().is_none());
    #[cfg(target_os = "macos")]
    assert_eq!(shortcuts::matching("new message")[0].1[0].0, "⌘N / ⌃N");
    Ok(())
}

#[test]
fn about_shows_the_build() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    s.run("about");
    let w = s.window::<AboutWindow>();
    s.shot(&w, "about");
    assert!(has(&w, VERSION));
    s.click(&w, "Copy Redacted Diagnostics");
    assert!(has(&w, "Copied"));
    assert!(clipboard::text().starts_with(&format!("Thurn {VERSION} ({HASH}) · ")));
    s.click(&w, "System");
    s.shot(&w, "about-system");
    assert!(has(&w, HASH));
    Ok(())
}

#[test]
fn activity_groups_attempts_and_diagnostics_hide_names() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    s.gui.activity.borrow_mut().clear();
    s.run("activity");
    let w = s.window::<crate::ui::tools::ActivityWindow>();
    let rows = || w.get_rows().iter().collect::<Vec<_>>();
    let private = "HTTP 401 private.example secret@email.invalid token=do-not-copy";
    let fail = |key: &str| s.gui.mail_activity(key.into(), MailUpdate::Failed { detail: private.into(), retry: Duration::from_secs(60), needs_sign_in: true });
    s.gui.mail_activity("first".into(), MailUpdate::Checked("Current".into()));
    fail("first");
    s.settle();
    assert!(!has(&w, private));
    s.click(&w, "Details");
    assert!(has(&w, private));
    fail("first");
    let row = rows().remove(0);
    assert!(row.error && row.expanded && row.summary.ends_with("first · Mail · Check sign-in · 2 attempts"), "{}", row.summary);
    assert!(row.times.contains("Last success") && row.times.contains("Retry scheduled for"));
    fail("second");
    s.gui.mail_activity("first".into(), MailUpdate::Download { folder: "Sensitive".into(), processed: 3, total: 5 });
    s.gui.record_activity("Saved", false);
    assert_eq!(rows()[1].progress, 0.6);
    assert_eq!(rows().len(), s.gui.activity.borrow().len());
    s.shot(&w, "activity");

    let mut report = DoctorReport::default();
    report.reset(&thurn_app::accounts::doctor_plan(&s.gui.cfg()));
    report.finish(0, &thurn_app::accounts::Check { account: "personal".into(), what: "host.invalid".into(), millis: 27, result: Err(private.into()) }, false);
    copy_diagnostics(&s.gui, Some(&report));
    let data = clipboard::text();
    for secret in ["first", "second", "private.example", "token", "do-not-copy", "Sensitive", "personal", "host.invalid", "@"] {
        assert!(!data.contains(secret), "{secret}");
    }
    assert!(data.contains("IMAP · Check sign-in · 27 ms") && data.contains("3/5") && data.contains("2 attempts"));
    assert_eq!(data.matches(&format!("{:?} · Check sign-in", Service::Mail)).count(), 2);

    s.gui.mail_activity("first".into(), MailUpdate::Checked("Recovered".into()));
    assert!(rows()[0].summary.ends_with("Recovered") && rows()[0].detail.is_empty());
    s.click(&w, "Clear");
    assert!(rows().is_empty() && s.gui.activity.borrow().is_empty());
    // A second call shows the same window.
    s.run("activity");
    assert_eq!(s.gui.frames.all().iter().filter(|f| f.is_open()).count(), 1 + usize::from(s.gui.main_frame().is_some()));
    Ok(())
}

const OFFLINE: &str = r#"{"storage":[{"name":"Test storage","enabled":true,"id":"d65c3a95-d61f-40b3-ab78-2a9c035fd849","bucket":"offline","access_key":"sample","endpoint":"https://unused.invalid"}],"rules":{}}"#;

#[test]
fn doctor_reports_each_check_and_reads_settings_again() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let file = s.gui.paths.data_dir.join("file-sharing.json");
    std::fs::write(&file, OFFLINE)?;
    s.run("doctor");
    let w = s.window::<crate::ui::tools::DoctorWindow>();
    assert_eq!(w.get_status(), "5 checks ready");
    s.click(&w, "Start");
    s.wait(|| w.get_status() == "0 passed · 3 failed · 2 skipped");
    assert!(w.get_can_start() && w.get_start_label() == "Retry");
    s.shot(&w, "doctor");
    let rows: Vec<_> = w.get_rows().iter().collect();
    assert_eq!(rows[4].account, "Test storage");
    assert!(rows[0].what.contains(" ms") && rows[1].detail.starts_with("Skipped · "));
    s.click(&w, "Copy Redacted Diagnostics");
    assert!(clipboard::text().contains("Connection Doctor\n1. IMAP · "));
    #[cfg(feature = "settings")]
    {
        w.invoke_edit(4);
        let settings = s.window::<crate::ui::settings::SettingsWindow>();
        s.shot(&settings, "doctor-edit-storage");
        let offline = ElementHandle::find_by_element_type_name(&settings, "LineEdit").any(|e| e.accessible_value().is_some_and(|v| v == "offline"));
        assert!(offline);
        s.key(&settings, slint::platform::Key::Escape, &[]);
    }
    std::fs::remove_file(file)?;
    s.click(&w, "Retry");
    s.wait(|| w.get_status() == "0 passed · 2 failed · 2 skipped");
    Ok(())
}

fn key(name: &str, secret: bool) -> KeyInfo {
    KeyInfo {
        protocol: Protocol::Pgp, fingerprint: if secret { "A012" } else { "B345" }.repeat(10), uids: vec![name.into(), format!("Work <{name}>")],
        secret, created: 0, expires: None, validity: "full".into(), revoked: false, expired: false, disabled: false, can_sign: true, can_encrypt: true,
    }
}

#[test]
fn keys_offer_only_what_fits_the_selection() -> anyhow::Result<()> {
    let s = Session::seeded("", |_, _| Ok(()))?;
    let revoked = KeyInfo { revoked: true, ..key("friend@example.org", false) };
    keys::KEYRING.set(Some(vec![key("second@example.org", true), revoked]));
    s.run("keys");
    let w = s.window::<crate::ui::tools::KeysWindow>();
    s.wait(|| w.get_pgp_loaded() && w.get_smime_loaded());
    let state = || ["Export Public Key…", "Delete…", "Assign to Identity…"].map(|b| enabled(&w, b));
    assert_eq!(state(), [false; 3]);
    s.click(&w, "second@example.org");
    assert_eq!(state(), [true, false, true]);
    s.shot(&w, "keys");
    s.key(&w, slint::platform::Key::DownArrow, &[]);
    assert_eq!(state(), [true, true, false]);
    let row = w.get_pgp().row_data(1).unwrap();
    assert!(row.bad && row.state == "Revoked · Public only" && row.info.ends_with("never expires   ·   signs, encrypts"));
    s.click(&w, "Delete…");
    let ask = s.window::<MessageDialog>();
    assert_eq!(ask.get_heading(), "Delete the key for friend@example.org?");
    s.click(&ask, "Cancel");
    s.click(&w, "Look Up by Address…");
    let ask = s.window::<TextDialog>();
    s.shot(&ask, "keys-look-up");
    s.click(&ask, "Cancel");

    s.key(&w, slint::platform::Key::UpArrow, &[]);
    s.click(&w, "Assign to Identity…");
    let assign = s.window::<crate::ui::tools::AssignKeyWindow>();
    s.shot(&assign, "assign-key");
    assert!(!enabled(&assign, "Review in Settings…"));
    let picker = s.labelled(&assign, "Identity");
    picker.mock_single_click(slint::platform::PointerEventButton::Left);
    s.settle();
    for _ in 0..2 { s.key(&assign, slint::platform::Key::DownArrow, &[]); }
    s.key(&assign, slint::platform::Key::Return, &[]);
    assert!(enabled(&assign, "Review in Settings…"));
    let before = std::fs::read(&s.gui.paths.config_file)?;
    s.click(&assign, "Review in Settings…");
    assert!(s.gui.frames.find::<crate::ui::tools::AssignKeyWindow>().is_none());
    assert_eq!(before, std::fs::read(&s.gui.paths.config_file)?);
    #[cfg(feature = "settings")]
    {
        let settings = s.window::<crate::ui::settings::SettingsWindow>();
        s.shot(&settings, "review-key");
        let assigned = || {
            let cfg = thurn_app::config::Config::load_for_setup(&s.gui.paths.config_file).unwrap();
            thurn_app::keys::identities(&cfg, &key("second@example.org", true)).iter().map(|i| i.assigned).collect::<Vec<_>>()
        };
        assert!(settings.get_dirty());
        assert_eq!(assigned(), [false, false]);
        s.click(&settings, "Save");
        s.wait(|| assigned() == [false, true]);
    }

    keys::KEYRING.set(Some(vec![]));
    s.click(&w, "Refresh the key list");
    s.wait(|| w.get_pgp().row_count() == 0);
    assert!(has(&w, "No keys yet. Choose Import or look up an address."));
    s.click(&w, "S/MIME");
    assert!(has(&w, "Export Certificate…") && !has(&w, "Look Up by Address…"));
    s.shot(&w, "keys-empty");
    Ok(())
}

/// Storage server on this computer, with the account saved and "first" allowed to send from it.
fn storage(s: &Session) -> anyhow::Result<(Settings, Arc<Mutex<Bucket>>)> {
    let bucket = Arc::new(Mutex::new(Bucket::default()));
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    listener.set_nonblocking(true)?;
    let account = Settings {
        enabled: true, name: "Storage".into(), bucket: "bucket".into(), access_key: "EXAMPLE".into(),
        endpoint: format!("http://{}", listener.local_addr()?), ..Settings::default()
    };
    let served = bucket.clone();
    std::thread::spawn(move || tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap()
        .block_on(async { mock(tokio::net::TcpListener::from_std(listener).unwrap(), served).await }));
    Accounts::save(&s.gui.paths, account.clone(), "synthetic")?;
    Accounts::set_rule(&s.gui.paths, "first", automatic(&account))?;
    Ok((account, bucket))
}

#[test]
fn stored_files_upload_share_revoke_and_delete() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    let (account, bucket) = storage(&s)?;
    s.run("stored-files");
    let w = s.window::<crate::ui::tools::StoredFilesWindow>();
    s.wait(|| !w.get_loading());
    assert_eq!(w.get_status(), "");
    assert_eq!((w.get_heading().as_str(), w.get_count().as_str()), ("Stored Files — Storage", "No stored files"));
    let name = "Résumé & budget.xlsx";
    let file = s.dir.path().join(name);
    std::fs::write(&file, BYTES)?;
    let upload = || {
        ANSWERS.with_borrow_mut(|a| a.push_back(vec![file.clone()]));
        s.click(&w, "Upload Files…");
        s.wait(|| w.get_ready() && !w.get_busy());
    };
    upload();
    assert_eq!(w.get_status(), "Uploaded 1 privately. 0 already stored, including 0 with active links.");
    upload();
    assert_eq!(w.get_status(), "Uploaded 0 privately. 1 already stored, including 0 with active links.");
    assert_eq!(bucket.lock().unwrap().uploads, 1);
    let row = || -> StoredFile { w.get_files().row_data(0).unwrap() };
    assert_eq!((row().name.as_str(), row().status.as_str(), row().expires.as_str(), row().active, row().revocable), (name, "Unshared", "—", false, false));

    let run = |op: &str| { w.invoke_run(0, op.into()); s.settle(); };
    s.click(&w, "Shared file actions");
    s.shot(&w, "stored-files-menu");
    s.click(&w, "Copy SHA-256");
    assert_eq!(clipboard::text().len(), 64);
    s.click(&w, "Actions");
    s.shot(&w, "stored-files-actions");
    s.key(&w, slint::platform::Key::Escape, &[]);
    run("renew");
    let days = s.window::<LinkDialog>();
    s.shot(&days, "link-days");
    assert_eq!(days.get_heading(), "Create a share link?");
    s.click(&days, "Create & Copy Link");
    s.wait(|| w.get_status() == "New link copied." && w.get_ready());
    assert!(clipboard::text().contains("X-Amz-Signature="));
    assert!(row().active && row().revocable && row().status == "Active");
    s.shot(&w, "stored-files");

    let saved = s.dir.path().join("copy.xlsx");
    ANSWERS.with_borrow_mut(|a| a.push_back(vec![saved.clone()]));
    s.click(&w, "Download and verify SHA-256…");
    s.wait(|| saved.exists() && w.get_status().starts_with("Saved"));
    assert_eq!(std::fs::read(saved)?, BYTES);

    // A file hidden by the search loses its check mark.
    s.click(&w, name);
    assert!(row().checked);
    w.set_query("other".into());
    w.invoke_filter_changed();
    assert_eq!(w.get_count(), "0 of 1 files");
    w.set_query("RÉSUMÉ".into());
    w.invoke_filter_changed();
    assert!(!row().checked && w.get_count() == "1 file");
    s.click(&w, "Share in New Message…");
    assert_eq!(w.get_status(), "Select a file first.");

    w.invoke_bulk("delete-expired".into());
    assert_eq!(w.get_status(), "No matching files.");
    w.invoke_bulk("revoke-shown".into());
    let ask = s.window::<MessageDialog>();
    assert_eq!(ask.get_heading(), "Revoke 1 file(s) in Storage?");
    s.click(&ask, "Revoke");
    s.wait(|| w.get_ready() && !w.get_busy());
    assert_eq!((w.get_status().as_str(), row().status.as_str()), ("Updated 1 files.", "Revoked"));

    s.click(&w, name);
    s.click(&w, "Share in New Message…");
    let ask = s.window::<MessageDialog>();
    assert_eq!(ask.get_heading(), "Share revoked files again?");
    s.click(&ask, "Cancel");
    #[cfg(feature = "compose")]
    {
        s.click(&w, "Share in New Message…");
        s.click(&s.window::<MessageDialog>(), "Include Files");
        let compose = s.window::<crate::ui::compose::ComposeWindow>();
        assert!(s.gui.frames.find::<crate::ui::tools::StoredFilesWindow>().is_none());
        assert_eq!(compose.get_attachments().iter().map(|f| f.name.to_string()).collect::<Vec<_>>(), [name]);
        s.shot(&compose, "stored-files-shared");
        s.run("stored-files");
    }
    let w = s.window::<crate::ui::tools::StoredFilesWindow>();
    s.wait(|| w.get_ready());
    let run = |op: &str| { w.invoke_run(0, op.into()); s.settle(); };
    run("delete");
    s.click(&s.window::<MessageDialog>(), "Delete");
    s.wait(|| w.get_status() == "Stored file deleted." && w.get_ready());
    assert!(bucket.lock().unwrap().data.is_empty());

    let vault = Settings { name: "Vault".into(), prefix: "vault".into(), read_only: true, id: "d65c3a95-d61f-40b3-ab78-2a9c035fd849".into(), ..account };
    Accounts::save(&s.gui.paths, vault, "synthetic")?;
    s.key(&w, slint::platform::Key::Escape, &[]);
    s.run("stored-files");
    let w = s.window::<crate::ui::tools::StoredFilesWindow>();
    s.wait(|| w.get_ready());
    w.invoke_switch_account(1);
    let w = s.window::<crate::ui::tools::StoredFilesWindow>();
    s.wait(|| w.get_ready());
    assert_eq!((w.get_heading().as_str(), w.get_account()), ("Stored Files — Vault", 1));
    assert!(w.get_location().ends_with(" · Read only") && !has(&w, "Upload Files…") && !has(&w, "Actions"));
    s.shot(&w, "stored-files-read-only");
    Ok(())
}

#[test]
fn storage_that_does_not_answer_leaves_only_refresh() -> anyhow::Result<()> {
    let s = Session::new(0)?;
    s.run("stored-files");
    assert!(s.gui.frames.find::<crate::ui::tools::StoredFilesWindow>().is_none());
    #[cfg(feature = "settings")]
    {
        let setup = s.window::<crate::ui::settings::SetupWindow>();
        s.shot(&setup, "add-storage");
        s.key(&setup, slint::platform::Key::Escape, &[]);
    }
    std::fs::write(s.gui.paths.data_dir.join("file-sharing.json"), OFFLINE)?;
    s.run("stored-files");
    let w = s.window::<crate::ui::tools::StoredFilesWindow>();
    s.wait(|| !w.get_loading());
    assert_eq!(w.get_count(), "Inventory unavailable");
    assert!(w.get_status_error() && enabled(&w, "Refresh") && !enabled(&w, "Actions"));
    assert!(has(&w, "Choose this storage account in a sender’s File Sharing settings to compose mail."));
    s.shot(&w, "stored-files-error");
    Ok(())
}

#[test]
#[ignore = "requires a disposable GNUPGHOME from scripts/test_gnupg.sh"]
fn keys_are_imported_exported_and_deleted() -> anyhow::Result<()> {
    assert!(std::env::var_os("GNUPGHOME").is_some());
    let s = Session::new(0)?;
    let (file, saved) = (s.dir.path().join("friend.asc"), s.dir.path().join("saved.asc"));
    std::fs::write(&file, FRIEND)?;
    s.run("keys");
    let w = s.window::<crate::ui::tools::KeysWindow>();
    s.wait(|| w.get_pgp_loaded());
    let count = w.get_pgp().row_count();
    ANSWERS.with_borrow_mut(|a| a.extend([vec![file], vec![saved.clone()]]));
    s.click(&w, "Import…");
    s.wait(|| w.get_pgp().row_count() == count + 1);
    assert!(w.get_status().ends_with(": 1 new, 0 already here"));
    w.set_pgp_current(w.get_pgp().iter().position(|k| k.name.contains("friend@example.org")).unwrap() as i32);
    s.click(&w, "Export Public Key…");
    s.wait(|| w.get_status().ends_with("(the public part only)"));
    assert!(std::fs::read_to_string(saved)?.starts_with("-----BEGIN PGP PUBLIC KEY BLOCK-----"));
    s.click(&w, "Delete…");
    s.click(&s.window::<MessageDialog>(), "Delete Key");
    s.wait(|| w.get_pgp().row_count() == count);
    assert_eq!(w.get_status(), "deleted");
    Ok(())
}

const FRIEND: &str = "\
-----BEGIN PGP PUBLIC KEY BLOCK-----

mDMEayuUoxYJKwYBBAHaRw8BAQdAUkG80B5OePyp7LjKfRQMekyX3mRBPWDQ4A6V
XHR+Y/20G0ZyaWVuZCA8ZnJpZW5kQGV4YW1wbGUub3JnPoivBBMWCgBXFiEEyj6k
mt1U2gkbo4B0897FQDyI1MkFAmsrlKMbFIAAAAAABAAObWFudTIsMi41KzEuMTIs
MCwzAhsDBQsJCAcCAiICBhUKCQgLAgQWAgMBAh4HAheAAAoJEPPexUA8iNTJ7QUB
AKVo0WvNIpRM5/z1WZDqSU9LNRy3IQtv/ln/hlERBaSOAQDOoZoT1KdBtZZyza+i
fOe5mSuAjf/X5OWpHKuz0NqdDg==
=X8CD
-----END PGP PUBLIC KEY BLOCK-----
";

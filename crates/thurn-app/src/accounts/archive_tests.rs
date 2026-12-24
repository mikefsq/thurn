use crate::{
    Paths, accounts,
    config::Config,
    maildir,
    platform::filesystem::file_id,
    store::{FolderState, SEEN, Store, local, local_pim, parse_header, sha_hex, test_util::{RAW, archive_profile as fixture}, verify::*},
};
use anyhow::Result;
use std::{fs, path::Path};

#[test]
fn deletion_crash_recovery() -> Result<()> {
    if let Some(home) = std::env::var_os("THURN_TEST_DELETE_HOME") {
        let paths = Paths {
            config_file: Path::new(&home).join("config.toml"),
            data_dir: Path::new(&home).join("data"),
        };
        accounts::remove_account(&paths, "test", true)?;
        panic!("removal finished without the requested interruption");
    }
    for step in ["before_delete_commit", "marked", "renamed_for_deletion", "detached", "purged",
        "before_index_commit", "index_cleared", "delete_settings", "delete_credentials"] {
        let (tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let old = fs::read_to_string(&paths.config_file)?;
        let cfg = accounts::validate_text(&old)?;
        let root = paths.mail().join("test");
        let other = s.upsert_folder("other", "INBOX", Some("/"), Some("inbox"), true)?;
        let book = s.upsert_book("test", "remote", "People")?;
        s.put_card(book, "card", "etag", "test")?;
        s.test_db().execute("INSERT INTO outbox(account,draft_id,digest,send_at,state)
            VALUES('test','scheduled','digest',1,'uncertain')", [])?;
        let staged = paths.data_dir.join("outbox").join(sha_hex(b"test\0scheduled"));
        fs::create_dir_all(&staged)?;
        fs::write(staged.join("copy"), RAW)?;
        fs::create_dir_all(paths.tokens())?;
        let token = paths.tokens().join("test.json");
        fs::write(&token, "fixture")?;
        let exit = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "accounts::archive_tests::deletion_crash_recovery"])
            .env("THURN_TEST_DELETE_HOME", tmp.path())
            .env("THURN_TEST_CRASH_AT", step)
            .env("THURN_HOME", tmp.path())
            .env("THURN_KEYRING", "0")
            .output()?;
        assert_eq!(exit.status.code(), Some(86), "{step}: {}", String::from_utf8_lossy(&exit.stderr));
        let old_rows = matches!(step, "before_delete_commit" | "marked" | "renamed_for_deletion" | "detached" | "purged" | "before_index_commit");
        assert_eq!(s.folder_named("test", "INBOX")?.is_some(), old_rows);
        assert_eq!(root.exists(), matches!(step, "before_delete_commit" | "marked"));
        assert_eq!(staged.exists(), matches!(step, "before_delete_commit" | "marked" | "renamed_for_deletion" | "detached"));
        assert_eq!(token.exists(), step != "delete_credentials");
        if step == "before_delete_commit" {
            assert!(!recovery_needed(&paths)?);
            assert_eq!(fs::read_to_string(&paths.config_file)?, old);
            let _guard = sync_guard(&paths, &cfg)?;
            continue;
        }
        assert!(recovery_needed(&paths)?);
        // Even an already open Store and old config must not start a worker.
        assert!(crate::sync::Engine::start_with_store(&cfg, &paths, std::sync::mpsc::channel().0, true, &s).is_err());
        if step != "delete_credentials" {
            assert!(Store::open(&paths).is_err());
            assert!(crate::store::maintenance::clean(&paths, |_| Ok(true)).is_err());
        }
        if step == "marked" {
            let edited = format!("{old}\n# external edit\n");
            fs::write(&paths.config_file, &edited)?;
            assert!(recover(&paths).is_err());
            assert_eq!(fs::read_to_string(&paths.config_file)?, edited);
            assert!(root.exists() && staged.exists());
            fs::write(&paths.config_file, &old)?;
            let aside = paths.data_dir.join("disconnected");
            fs::rename(paths.mail(), &aside)?;
            fs::create_dir_all(&root)?;
            fs::write(root.join("keep"), "other")?;
            assert!(recover(&paths).is_err());
            assert_eq!(fs::read_to_string(root.join("keep"))?, "other");
            fs::rename(paths.mail(), paths.data_dir.join("other-copy"))?;
            fs::rename(aside, paths.mail())?;
        }
        if matches!(step, "renamed_for_deletion" | "detached" | "purged" | "before_index_commit") {
            fs::create_dir(&root)?;
            fs::write(root.join("keep"), "other")?;
        }
        recover(&paths)?;
        assert!(recover(&paths)?.is_none());
        assert!(!recovery_needed(&paths)?);
        assert!(!token.exists() && !staged.exists());
        if matches!(step, "renamed_for_deletion" | "detached" | "purged" | "before_index_commit") {
            assert_eq!(fs::read_to_string(root.join("keep"))?, "other");
        } else {
            assert!(!root.exists());
        }
        assert!(sync_guard(&paths, &cfg).is_err());
        assert!(accounts::validate_text(&fs::read_to_string(&paths.config_file)?)?.accounts.is_empty());
        let reopened = Store::open(&paths)?;
        assert_eq!(reopened.folder_named("other", "INBOX")?, Some(other));
        assert!(reopened.folder_named("test", "INBOX")?.is_none());
        assert!(reopened.cards(None)?.is_empty());
        assert_eq!(reopened.test_db().query_row("SELECT count(*) FROM messages", [], |r| r.get::<_,i64>(0))?, 0);
    }
    Ok(())
}

// Kill a separate process without unwinding. The test process opens
// the real WAL and Maildir left behind, just as the next launch would.
#[test]
fn archive_crash_recovery() -> Result<()> {
    if let Some(home) = std::env::var_os("THURN_TEST_CRASH_HOME") {
        let paths = Paths {
            config_file: Path::new(&home).join("config.toml"),
            data_dir: Path::new(&home).join("data"),
        };
        let checked = verify(&paths, "test", |_, _| true)?;
        let request = checked.renamed_request(&paths, "Recovered", true, true)?;
        convert_with_sync(&paths, &request, |_, _, _| Ok(()))?;
        panic!("conversion finished without the requested interruption");
    }
    for step in ["before_commit", "after_commit", "marker", "rename", "settings", "credentials"] {
        let (tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let id = s.max_message_id()?;
        let dir = s.dir(f)?;
        let rel = maildir::list(&dir)?[0].rel();
        let inode = file_id(&dir.join(&rel))?;
        let cal = s.upsert_calendar("test", "remote", "Calendar", "", false, false)?;
        s.put_event(cal, "event", "etag", "BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20270101T090000Z\r\nSUMMARY:Lunch\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
        let book = s.upsert_book("test", "remote", "People")?;
        s.put_card(book, "card", "etag", &thurn_ical::vcard::Card::new("person", "Robin").to_string())?;
        fs::create_dir_all(paths.tokens())?;
        let token = paths.tokens().join("test.json");
        fs::write(&token, "fixture")?;
        let before = fs::read_to_string(&paths.config_file)?;
        let old_cfg = accounts::validate_text(&before)?;
        drop(s);
        let exit = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "accounts::archive_tests::archive_crash_recovery"])
            .env("THURN_TEST_CRASH_HOME", tmp.path())
            .env("THURN_TEST_CRASH_AT", step)
            .env("THURN_HOME", tmp.path())
            .env("THURN_KEYRING", "0")
            .output()?;
        assert_eq!(exit.status.code(), Some(86), "{step}: {}", String::from_utf8_lossy(&exit.stderr));
        let source = paths.mail().join("test");
        let target = paths.mail().join("Recovered");
        if step == "before_commit" {
            assert!(recover(&paths)?.is_none());
            assert_eq!(fs::read_to_string(&paths.config_file)?, before);
            assert!(token.exists() && !target.exists());
            assert!(!source.join(local::ARCHIVE_MARKER).exists());
            let s = Store::open(&paths)?;
            assert_eq!(s.dir(f)?, dir);
            assert_eq!(s.calendars()?[0].account, "test");
            assert_eq!(s.books()?[0].account, "test");
            continue;
        }
        assert!(sync_guard(&paths, &old_cfg).is_err());
        assert_eq!(token.exists(), step != "credentials");
        if step == "after_commit" {
            assert!(Store::open(&paths).is_err());
            assert!(crate::store::maintenance::clean(&paths, |_| Ok(true)).is_err());
            // Never clobber new settings or a directory created during downtime.
            let edited = format!("{before}\n# external edit\n");
            fs::write(&paths.config_file, &edited)?;
            assert!(recover(&paths).is_err());
            assert_eq!(fs::read_to_string(&paths.config_file)?, edited);
            assert!(!source.join(local::ARCHIVE_MARKER).exists());
            fs::write(&paths.config_file, &before)?;
            fs::create_dir(&target)?;
            fs::write(target.join("keep"), "other")?;
            assert!(recover(&paths).is_err());
            assert_eq!(fs::read_to_string(target.join("keep"))?, "other");
            assert!(token.exists());
            fs::rename(&target, paths.mail().join("other"))?;
        }
        if step == "rename" {
            fs::rename(&target, &source)?;
            fs::create_dir(&target)?;
            fs::rename(&source, paths.mail().join("disconnected"))?;
            assert!(recover(&paths).is_err());
            assert!(!target.join(local::ARCHIVE_MARKER).exists());
            fs::remove_dir(&target)?;
            fs::rename(paths.mail().join("disconnected"), &target)?;
        }
        recover(&paths)?;
        assert!(recover(&paths)?.is_none());
        let cfg = Config::load(&paths.config_file)?;
        assert!(cfg.accounts.is_empty() && cfg.local.len() == 1);
        assert_eq!(cfg.local[0].path, target);
        assert_eq!(fs::read_to_string(target.join(local::ARCHIVE_MARKER))?, cfg.local[0].name);
        assert!(!source.exists() && !token.exists());
        let s = Store::open(&paths)?;
        let _guard = sync_guard(&paths, &cfg)?;
        assert_eq!(s.folder_named(&cfg.local[0].name, "INBOX")?, Some(f));
        assert_eq!(file_id(&s.dir(f)?.join(&rel))?, inode);
        assert_eq!(s.load_complete_body(id)?.as_deref(), Some(RAW));
        assert_eq!(s.events(None)?.len(), 1);
        assert_eq!(s.cards(None)?.len(), 1);
        assert_eq!(s.calendars()?[0].account, crate::config::LOCAL_PIM);
        assert_eq!(s.books()?[0].account, crate::config::LOCAL_PIM);
        assert_eq!(s.test_db().query_row("SELECT count(*) FROM pending_conversions", [], |r| r.get::<_,i64>(0))?, 0);
    }
    Ok(())
}

#[test]
fn published_archive_is_usable_while_credential_cleanup_waits() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let id = s.max_message_id()?;
    let checked = verify(&paths, "test", |_, _| true)?;
    assert!(!recovery_needed(&paths)?);
    // An inaccessible token directory produces the same retry as a locked keyring.
    fs::write(paths.tokens(), "unavailable")?;
    let notice = accounts::convert_archive(&paths, &checked.request(false, false))?;
    assert!(notice.contains("db clean"));
    assert!(recovery_needed(&paths)?);
    let cfg = Config::load(&paths.config_file)?;
    assert_eq!(cfg.local[0].path, checked.maildir);
    let guard = sync_guard(&paths, &cfg)?;
    let reopened = Store::open(&paths)?;
    assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
    fs::remove_file(paths.tokens())?;
    fs::create_dir_all(paths.tokens())?;
    let token = paths.tokens().join("test.json");
    fs::write(&token, "fixture")?;
    recover(&paths)?;
    assert!(token.exists());
    drop(guard);
    recover(&paths)?;
    assert!(!token.exists());
    assert!(!recovery_needed(&paths)?);
    assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
    Ok(())
}

#[test]
fn live_rename_preserves_index_and_future_delivery() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let id = s.max_message_id()?;
    let initial = verify(&paths, "test", |_, _| true)?;
    let root = &initial.maildir;
    let old = s.dir(f)?;
    let inode = file_id(&old)?;
    let before = fs::read(&paths.config_file)?;
    fs::create_dir(root.with_file_name("In use"))?;
    for invalid in ["", "../outside", "a/b", "In use", " bad", ".", ".."] {
        assert!(Store::rename_maildir(&paths, "test", root, invalid).is_err());
    }
    assert_eq!(fs::read(&paths.config_file)?, before);
    let dest = Store::rename_maildir(&paths, "test", root, "Personal mail")?;
    assert!(!root.exists());
    assert_eq!(s.dir(f)?, dest.join("INBOX"));
    assert_eq!(file_id(&s.dir(f)?)?, inode);
    assert_eq!(s.load_complete_body(id)?.as_deref(), Some(RAW));
    assert!(accounts::convert_archive(&paths, &initial.request(false, false)).is_err());
    let cfg = Config::load(&paths.config_file)?;
    assert_eq!(cfg.accounts[0].name, "test");
    assert_eq!(cfg.accounts[0].label(), "test");
    assert_eq!(
        cfg.accounts[0].maildir_name.as_deref(),
        Some("Personal mail")
    );
    let child = s.upsert_folder("test", "Saved/Work", Some("/"), None, true)?;
    assert_eq!(s.dir(child)?, dest.join("Saved/Work"));
    s.set_folder_remote(child, "box")?;
    s.rename_remote_folders("test", &std::collections::HashMap::from([("box", "Filed")]))?;
    assert_eq!(s.dir(child)?, dest.join("Filed"));
    assert!(!root.exists());
    let next = Store::rename_maildir(&paths, "test", &dest, "Renamed")?;
    let other = paths.data_dir.join("other");
    accounts::update(
        &paths.config_file,
        "test",
        &[(
            vec!["mail_dir"],
            accounts::Value::Str(other.display().to_string()),
        )],
    )?;
    assert!(Store::rename_maildir(&paths, "test", &next, "Again").is_err());
    let reopened = Store::open(&paths)?;
    assert_eq!(reopened.dir(f)?, other.join("Renamed/INBOX"));
    assert_eq!(reopened.load_complete_body(id)?.as_deref(), Some(RAW));
    assert!(!next.exists());
    accounts::remove_account(&paths, "test", true)?;
    assert!(!other.join("Renamed").exists());
    Ok(())
}

#[test]
fn restore_renamed_maildir_on_a_fresh_profile() -> Result<()> {
    let (tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let old = paths.mail().join("test");
    let source = Store::rename_maildir(&paths, "test", &old, "Work mail")?;
    let backup = tmp.path().join("settings.backup");
    accounts::export(&paths, &backup, "fixture")?;
    let fresh = Paths {
        config_file: tmp.path().join("fresh/config.toml"),
        data_dir: tmp.path().join("fresh/data"),
    };
    let dest = fresh.mail().join("Work mail");
    accounts::import(&fresh, &backup, "fixture", false)?;
    assert!(dest.is_dir());
    #[cfg(unix)]
    assert_eq!(crate::platform::permissions::mode(&fs::metadata(&dest)?) & 0o077, 0);
    assert!(!fresh.mail().join("test").exists());
    let restored = Store::open(&fresh)?;
    let inbox = restored.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
    assert_eq!(restored.dir(inbox)?, dest.join("INBOX"));
    assert!(maildir::intact(&restored.dir(inbox)?));
    assert!(maildir::list(&restored.dir(inbox)?)?.is_empty());
    let inode = file_id(&dest)?;
    accounts::import(&fresh, &backup, "fixture", true)?;
    assert_eq!(file_id(&dest)?, inode);
    assert_eq!(Store::open(&fresh)?.dir(inbox)?, dest.join("INBOX"));

    // A disconnected volume must not become an empty replacement cache.
    fs::rename(&dest, dest.with_file_name("offline"))?;
    assert!(accounts::import(&fresh, &backup, "fixture", true).is_err());
    assert!(Store::open(&fresh).is_err());
    assert!(!dest.exists());
    assert!(source.join("INBOX").exists());
    Ok(())
}

#[test]
fn restore_named_maildir_checks_ownership_and_custom_parent() -> Result<()> {
    let (tmp, paths, _s, _f) = fixture(false)?;
    let parent = tmp.path().join("custom");
    let dest = parent.join("Work mail");
    let config = fs::read_to_string(&paths.config_file)?.replace(
        "name='test'",
        &format!("name='test'\nmaildir_name='Work mail'\nmail_dir='{}'", parent.display()),
    );
    fs::write(&paths.config_file, config)?;
    let backup = tmp.path().join("settings.backup");
    accounts::export(&paths, &backup, "fixture")?;
    let fresh = Paths {
        config_file: tmp.path().join("fresh/config.toml"),
        data_dir: tmp.path().join("fresh/data"),
    };
    fs::create_dir_all(&dest)?;
    fs::write(dest.join("keep"), RAW)?;
    assert!(accounts::import(&fresh, &backup, "fixture", false).is_err());
    assert_eq!(fs::read(dest.join("keep"))?, RAW);
    assert!(!fresh.config_file.exists());
    let other = parent.join("other");
    fs::rename(&dest, &other)?;
    crate::platform::filesystem::test_link_dir(&other, &dest)?;
    assert!(accounts::import(&fresh, &backup, "fixture", false).is_err());
    #[cfg(unix)]
    fs::remove_file(&dest)?;
    #[cfg(windows)]
    fs::remove_dir(&dest)?;
    accounts::import(&fresh, &backup, "fixture", false)?;
    let restored = Store::open(&fresh)?;
    let f = restored.upsert_folder("test", "INBOX", None, Some("inbox"), true)?;
    assert_eq!(restored.dir(f)?, dest.join("INBOX"));
    assert!(!fresh.mail().join("Work mail").exists());
    Ok(())
}

#[test]
fn renamed_maildir_survives_restart_and_conversion() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let old = s.dir(f)?.parent().unwrap().to_owned();
    let dest = Store::rename_maildir(&paths, "test", &old, "Work")?;
    // Simulate interruption either side of the physical rename.
    for moved in [false, true] {
        s.set_state("test", "maildir_name", None)?;
        s.test_db().execute("UPDATE folders SET dir='test/INBOX' WHERE id=?1", [f])?;
        if !moved {
            fs::rename(&dest, &old)?;
        }
        assert_eq!(Store::open(&paths)?.dir(f)?, dest.join("INBOX"));
        assert!(!old.exists());
    }
    let v = verify(&paths, "test", |_, _| true)?;
    assert_eq!(v.maildir, dest);
    accounts::convert_archive(&paths, &v.request(false, false))?;
    assert_eq!(Config::load(&paths.config_file)?.local[0].path, dest);
    Ok(())
}

#[test]
fn removing_account_clears_index_without_deleting_files() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(true)?;
    s.store_body(f, 1, RAW)?;
    let id = s.max_message_id()?;
    let path = s.dir(f)?.join(maildir::list(&s.dir(f)?)?[0].rel());
    let c = s.upsert_calendar("test", "/calendar", "Test", "", false, false)?;
    s.put_event(c, "event", "etag", "event")?;
    let b = s.upsert_book("test", "/book", "Test")?;
    s.put_card(b, "card", "etag", "card")?;
    local_pim::create_calendar(&paths, "Personal", "")?;
    local_pim::create_book(&paths, "Personal")?;
    s.test_db().execute_batch("
        INSERT INTO spam_feedback(account,digest,spam) VALUES('test','digest',1);
        INSERT INTO invite_sources VALUES('file.ics','test','message',1,'digest');
        INSERT INTO applied(file) VALUES('file.ics');
        INSERT INTO calendar_log(at,direction,outcome,method,account,uid,summary,people,detail)
            VALUES(0,'in','ok','REQUEST','test','uid','event','person','note');
        INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('test','due','a',0,'scheduled');
        INSERT INTO outbox(account,draft_id,digest,send_at,state,parent_account,parent_digest,answer_account,answer_id)
            VALUES('other','other-draft','b',0,'scheduled','test','a','test','id');
        INSERT INTO sent_actions(sent_account,sent_id,source_account,source_id,kind)
            VALUES('other','sent','test','original',1);
    ")?;
    let (_, removal) = accounts::Removal::review(&paths, &s, "test")?;
    assert_eq!((removal.scheduled, removal.recovery), (1, 0));
    assert!(path.starts_with(removal.path.as_ref().unwrap()));
    s.test_db().execute("UPDATE outbox SET state='review' WHERE account='test'", [])?;
    assert!(removal.apply(&paths, true).unwrap_err().to_string().contains("outbox changed"));
    assert!(path.exists());
    s.test_db().execute("UPDATE outbox SET state='scheduled' WHERE account='test'", [])?;
    let other = Store::open(&paths)?;
    let old = other.upsert_folder("retained", "INBOX", None, Some("inbox"), true)?;
    other.insert_headers(old, &[parse_header(1, RAW, None, RAW.len() as u32, SEEN)])?;
    other.store_body(old, 1, RAW)?;
    let cfg = Config::load(&paths.config_file)?;
    let scope: Vec<_> = s.configured_folders(&cfg)?.iter().map(|f| f.id).collect();
    assert_eq!(scope, vec![f]);
    assert_eq!(s.search("subject:Archive", Some(&scope), 1)?[0].id, id);
    fs::create_dir_all(paths.tokens())?;
    let token = paths.tokens().join("test.json");
    fs::write(&token, "fixture")?;
    let guard = sync_guard(&paths, &cfg)?;
    assert!(accounts::remove_account(&paths, "test", false).is_err());
    drop(guard);
    // Even a failure late in the transaction must roll back earlier deletes.
    s.test_db().execute_batch("CREATE TRIGGER fail_removal BEFORE DELETE ON folders BEGIN SELECT RAISE(ABORT,'test rollback'); END;")?;
    assert!(accounts::remove_account(&paths, "test", false).is_err());
    assert!(Config::load(&paths.config_file)?.account("test").is_ok());
    assert_eq!(s.events(Some(c))?.len(), 1);
    s.test_db().execute_batch("DROP TRIGGER fail_removal")?;

    assert!(token.exists());
    let (remaining, _, warning) = accounts::remove_account(&paths, "test", false)?;
    assert!(warning.is_none() && !token.exists());
    assert_eq!(fs::read(path)?, RAW);
    assert!(s.configured_folders(&remaining)?.is_empty());
    assert!(s.row(id)?.is_none());
    assert!(s.cards(Some(b))?.is_empty() && s.events(Some(c))?.is_empty());
    assert_eq!(s.books()?.len(), 1);
    assert_eq!(s.calendars()?.len(), 1);
    assert_eq!(s.search("subject:Archive", None, 10)?.len(), 1);
    assert_eq!(s.search("Archive", None, 10)?[0].folder_id, old);
    for table in [
        "folders",
        "account_state",
        "calendars",
        "books",
        "invite_sources",
        "calendar_log",
        "spam_feedback",
        "outbox",
    ] {
        let sql = format!("SELECT count(*) FROM {table} WHERE account='test'");
        assert_eq!(
            s.test_db().query_row(&sql, [], |r| r.get::<_, i64>(0))?,
            0,
            "{table}"
        );
    }
    assert!(s.test_db().query_row(
        "SELECT
        NOT EXISTS(SELECT 1 FROM folder_revisions WHERE folder=?1)
        AND NOT EXISTS(SELECT 1 FROM applied WHERE file='file.ics')
        AND NOT EXISTS(SELECT 1 FROM sent_actions)
        AND EXISTS(SELECT 1 FROM outbox WHERE account='other' AND state='scheduled'
            AND parent_account IS NULL AND answer_account IS NULL)
        AND NOT EXISTS(SELECT 1 FROM pragma_foreign_key_check)",
        [f],
        |r| r.get::<_, bool>(0)
    )?);
    Ok(())
}

#[test]
fn deleting_an_incomplete_cache_preserves_local_archives() -> Result<()> {
    let (_tmp, paths, store, folder) = fixture(false)?;
    let cache = store.dir(folder)?;
    assert!(cache.is_dir());
    let archive = paths.data_dir.join("saved");
    maildir::create(&archive)?;
    let file = archive.join("new/original");
    fs::write(&file, RAW)?;
    accounts::add_local(&paths, "Saved", &archive)?;
    assert!(verify(&paths, "test", |_, _| true).is_err());

    accounts::remove_account(&paths, "test", true)?;
    let cfg = Config::load(&paths.config_file)?;
    assert!(cfg.accounts.is_empty());
    assert!(!cache.exists());
    assert_eq!(cfg.local[0].path, archive);
    assert_eq!(fs::read(file)?, RAW);
    Ok(())
}

#[test]
fn converts_in_place_and_replaces_the_online_account() -> Result<()> {
    for pim in [false, true] {
        let (_tmp, paths, s, f) = fixture(pim)?;
        let sub = s.upsert_folder("test", "Parent/Child", Some("/"), None, true)?;
        s.set_folder_state(
            sub,
            FolderState {
                uidvalidity: 1,
                ..Default::default()
            },
        )?;
        let cfg = Config::load(&paths.config_file)?;
        s.record_inventory(&cfg.accounts[0], true, [f, sub].into_iter())?;
        s.store_body(f, 1, RAW)?;
        let id = s.max_message_id()?;
        let path = s.dir(f)?.join(maildir::list(&s.dir(f)?)?[0].rel());
        let before = stamp(&path, &fs::metadata(&path)?)?;
        let v = verify(&paths, "test", |_, _| true)?;
        assert_eq!((v.messages, v.folders), (1, 2));
        fs::create_dir_all(paths.tokens())?;
        let token = paths.tokens().join("test.graph-m.json");
        let other = paths.tokens().join("other.json");
        fs::write(&token, "fixture")?;
        fs::write(&other, "keep")?;
        let guard = sync_guard(&paths, &cfg)?;
        assert!(accounts::convert_archive(&paths, &v.request(true, true)).is_err());
        assert!(token.exists());
        drop(guard);
        accounts::convert_archive(&paths, &v.request(false, false))?;
        assert!(!token.exists());
        assert!(other.exists());
        assert!(sync_guard(&paths, &cfg).is_err());
        let cfg = Config::load(&paths.config_file)?;
        assert!(cfg.accounts.is_empty());
        assert_eq!(cfg.account_label(&cfg.local[0].name), "test");
        assert_eq!(cfg.mail_accounts().count(), 0);
        let local = &cfg.local[0];
        let store = Store::open(&paths)?;
        store.scan_local(local)?;
        assert_eq!(store.folder_named(&local.name, "INBOX")?, Some(f));
        assert_eq!(store.folder_named(&local.name, "Parent/Child")?, Some(sub));
        assert_eq!(store.max_message_id()?, id);
        let (dir, _, rel) = store.local_message(local, id)?;
        assert_eq!(dir.join(rel), path);
        assert_eq!(stamp(&path, &fs::metadata(&path)?)?, before);
        assert_eq!(maildir::list(&dir)?[0].flags(), SEEN);
        accounts::remove_account(&paths, &local.name, true)?;
        assert_eq!(fs::read(&path)?, RAW);
    }
    Ok(())
}

#[test]
fn rename_and_choose_local_collections_independently() -> Result<()> {
    use crate::{addressbook, calendar, config::LOCAL_PIM};
    for (calendars, contacts) in [(true, true), (true, false), (false, true), (false, false)] {
        let (_tmp, paths, s, f) = fixture(true)?;
        s.store_body(f, 1, RAW)?;
        let entry = maildir::list(&s.dir(f)?)?[0].rel();
        let inode = file_id(&s.dir(f)?.join(&entry))?;
        let c = s.upsert_calendar(
            "test",
            "https://example.org/home",
            "Personal",
            "#aabbcc",
            true,
            true,
        )?;
        s.put_event(c,"event","etag","BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VEVENT\r\nUID:one\r\nDTSTART:20270101T090000Z\r\nSUMMARY:Lunch\r\nRRULE:FREQ=WEEKLY\r\nEND:VEVENT\r\nEND:VCALENDAR\r\n")?;
        s.put_event(c,"task","etag","BEGIN:VCALENDAR\r\nVERSION:2.0\r\nBEGIN:VTODO\r\nUID:two\r\nSUMMARY:Shop\r\nEND:VTODO\r\nEND:VCALENDAR\r\n")?;
        let b = s.upsert_book("test", "https://example.org/people", "People")?;
        s.put_card(
            b,
            "robin",
            "etag",
            &thurn_ical::vcard::Card::new("person", "Robin").to_string(),
        )?;
        let mut group = thurn_ical::vcard::Card::new_group("group", "Friends");
        group.set_members(&["person".to_owned()]);
        s.put_card(b, "group", "etag", &group.to_string())?;
        local_pim::create_book(&paths, "People")?;
        local_pim::create_calendar(&paths, "Personal", "")?;
        s.upsert_book("unrelated", "abc", "Other")?;
        s.upsert_calendar("unrelated", "xyz", "Other", "", false, false)?;
        let v = verify(&paths, "test", |_, _| true)?;
        assert_eq!((v.calendars, v.books), (Some(1), Some(1)));
        let request = v.renamed_request(&paths, "Mail 2026", calendars, contacts)?;
        let target = v.maildir.with_file_name("Mail 2026");
        let mut called = false;
        convert_with_sync(
            &paths,
            &Request::read(request.pipe()?)?,
            |acct, cal, cards| {
                assert_eq!(acct.name, "test");
                assert_eq!((cal, cards), (calendars, contacts));
                called = true;
                Ok(())
            },
        )?;
        assert_eq!(called, calendars || contacts);
        let cfg = Config::load(&paths.config_file)?;
        assert!(cfg.accounts.is_empty());
        assert_eq!(cfg.local[0].path, target);
        assert_eq!(cfg.account_label(&cfg.local[0].name), "test");
        assert!(!v.maildir.exists());
        assert!(target.join(local::ARCHIVE_MARKER).exists());
        let store = Store::open(&paths)?;
        store.scan_local(&cfg.local[0])?;
        let (dir, _, rel) = store.local_message(&cfg.local[0], s.max_message_id()?)?;
        assert!(dir.starts_with(&target));
        assert_eq!(file_id(&dir.join(&rel))?, inode);
        assert_eq!(fs::read(dir.join(rel))?, RAW);
        let cals = calendar::visible_calendars(&store, &cfg)?;
        let books = addressbook::books(&store, &cfg)?;
        assert_eq!(cals.len(), 1 + usize::from(calendars));
        assert_eq!(books.len(), 1 + usize::from(contacts));
        assert!(!store.books()?.iter().any(|b| b.account == "test"));
        assert!(!store.calendars()?.iter().any(|c| c.account == "test"));
        assert!(store.books()?.iter().any(|b| b.account == "unrelated"));
        assert!(store.calendars()?.iter().any(|c| c.account == "unrelated"));
        if calendars {
            let cal = cals.iter().find(|c| c.name == "Personal (test)").unwrap();
            assert!(cal.is_local() && !cal.readonly && !cal.delegated && cal.has_tasks());
            assert_eq!(cal.color, "#aabbcc");
            let items = calendar::objects_in(&store, Some(cal.id))?;
            assert_eq!(items.len(), 2);
            let tasks = calendar::tasks(&cals, &items);
            assert_eq!(tasks.len(), 1);
            assert_eq!(tasks[0].binding.uid, "two");
            assert!(calendar::export_ics(&store, cal)?.contains("RRULE:FREQ=WEEKLY"));
            crate::send::block_on(calendar::change_task(
                &cfg.pim_account(LOCAL_PIM)?,
                &paths,
                cal,
                &tasks[0],
                calendar::TaskChange::SetDone(true),
            ))?;
        }
        if contacts {
            let book = books.iter().find(|b| b.name == "People (test)").unwrap();
            assert_eq!(book.account, LOCAL_PIM);
            let cards = addressbook::entries(&store, std::slice::from_ref(book))?;
            assert_eq!(cards.len(), 2);
            assert!(cards.iter().any(|e| e.card.members() == ["person"]));
            let e = cards.iter().find(|e| e.card.uid() == "person").unwrap();
            let mut card = e.card.clone();
            card.set_text("FN", "Alex");
            local_pim::save_card(&paths, book, Some(e), &card)?;
        }
    }
    Ok(())
}

#[test]
#[ignore = "requires the local Radicale test server"]
fn final_sync_from_radicale_before_conversion() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let mut text = fs::read_to_string(&paths.config_file)?;
    for service in ["cal", "dav"] {
        text.push_str(&format!(
            "[account.{service}]\nurl='http://127.0.0.1:31232/'\nuser='test'\npassword='pass'\n"
        ));
    }
    fs::write(&paths.config_file, text)?;
    let v = verify(&paths, "test", |_, _| true)?;
    assert_eq!((v.calendars, v.books), (Some(0), Some(0)));
    accounts::convert_archive(&paths, &v.request(true, true))?;
    assert!(
        s.calendars()?
            .iter()
            .any(|c| c.account == crate::config::LOCAL_PIM)
    );
    assert!(
        s.books()?
            .iter()
            .any(|b| b.account == crate::config::LOCAL_PIM)
    );
    Ok(())
}

#[test]
fn old_settings_cannot_reclaim_a_converted_archive() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    let before = fs::read(&paths.config_file)?;
    let backup = paths.data_dir.join("before.backup");
    accounts::export(&paths, &backup, "fixture")?;
    s.store_body(f, 1, RAW)?;
    let dir = s.dir(f)?;
    let file = dir.join(maildir::list(&dir)?[0].rel());
    accounts::convert_archive(
        &paths,
        &verify(&paths, "test", |_, _| true)?.request(true, true),
    )?;
    let after = fs::read(&paths.config_file)?;
    assert!(accounts::import(&paths, &backup, "fixture", true).is_err());
    assert_eq!(fs::read(&paths.config_file)?, after);
    fs::write(&paths.config_file, before)?;
    assert!(accounts::remove_account(&paths, "test", true).is_err());
    assert!(Store::open(&paths).is_err());
    assert_eq!(fs::read(&file)?, RAW);
    Ok(())
}

#[test]
fn incomplete_or_changed_cache_never_converts() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    let before = fs::read(&paths.config_file)?;
    let check = || verify(&paths, "test", |_, _| true);
    assert!(
        check()
            .err()
            .unwrap()
            .to_string()
            .contains("1 have only headers")
    );
    s.mark_body_unavailable(f, &[1])?;
    assert!(
        check()
            .err()
            .unwrap()
            .to_string()
            .contains("1 are unavailable")
    );
    s.store_partial(f, 1, b"Subject: partial\r\n\r\ntext")?;
    assert!(
        check()
            .err()
            .unwrap()
            .to_string()
            .contains("1 have deferred")
    );
    assert_eq!(s.downloads_due(f, None, 1000, 1, true)?.len(), 1);
    s.store_body(f, 1, RAW)?;
    assert!(verify(&paths, "test", |_, _| false).is_err());
    let proof = check()?.request(true, true);
    let dir = s.dir(f)?;
    let path = dir.join(maildir::list(&dir)?[0].rel());
    let extra = dir.join("new/extra");
    fs::write(&extra, RAW)?;
    assert!(check().is_err());
    fs::remove_file(extra)?;
    fs::write(&path, b"corrupt")?;
    assert!(check().is_err());
    assert!(accounts::convert_archive(&paths, &proof).is_err());
    fs::remove_file(path)?;
    assert!(check().is_err());
    assert_eq!(fs::read(&paths.config_file)?, before);
    assert_eq!(s.folder_named("test", "INBOX")?, Some(f));
    Ok(())
}

#[test]
fn remote_protocols_require_a_finished_listing_and_drop_server_ids() -> Result<()> {
    for graph in [true, false] {
        let (_tmp, paths, s, f) = fixture(false)?;
        let auth = if graph {
            "[account.graph]\nreceive=true\n[account.auth]\nmethod='oauth2'\nprovider='microsoft'"
        } else {
            "[account.jmap]\nurl='https://example.org'\nuser='me'\n[account.auth]\nmethod='password'"
        };
        fs::write(
            &paths.config_file,
            format!(
                "[[account]]\nname='test'\n[[account.identity]]\naddress='me@example.org'\n{auth}"
            ),
        )?;
        let cfg = Config::load(&paths.config_file)?;
        s.record_inventory(&cfg.accounts[0], true, [f].into_iter())?;
        s.set_folder_remote(f, "box")?;
        s.test_db().execute(
            "INSERT INTO remote_ids(folder_id,uid,rid) VALUES(?1,1,'remote')",
            [f],
        )?;
        s.store_body(f, 1, RAW)?;
        assert!(verify(&paths, "test", |_, _| true).is_err());
        if graph {
            s.set_state("test", &format!("graph.window.{f}.box"), Some("All"))?;
            s.set_state("test", &format!("graph.delta.{f}.box"), Some("cursor"))?;
        } else {
            s.set_state("test", "jmap.window", Some("All"))?;
            s.set_state("test", "jmap.membership_verified", Some("1"))?;
        }
        let verified = verify(&paths, "test", |_, _| true)?;
        accounts::convert_archive(&paths, &verified.request(true, true))?;
        assert!(s.rid_for(f, 1)?.is_none());
        assert_eq!(
            s.load_complete_body(s.max_message_id()?)?.as_deref(),
            Some(RAW)
        );
    }
    Ok(())
}

#[test]
fn rejects_stale_inventory_and_pending_work() -> Result<()> {
    let (_tmp, paths, s, f) = fixture(false)?;
    s.store_body(f, 1, RAW)?;
    let check = || verify(&paths, "test", |_, _| true);
    let proof = check()?.request(true, true);
    s.test_db().execute("UPDATE folders SET server_exists=2", [])?;
    assert!(check().is_err());
    s.test_db().execute("UPDATE folders SET server_exists=1", [])?;
    s.test_db().execute("INSERT INTO outbox(account,draft_id,digest,send_at,state) VALUES('test','draft','digest',1,'scheduled')",[])?;
    assert!(check().is_err());
    s.test_db().execute("DELETE FROM outbox", [])?;
    fs::write(
        &paths.config_file,
        format!("{}\n# edited", fs::read_to_string(&paths.config_file)?),
    )?;
    assert!(accounts::convert_archive(&paths, &proof).is_err());
    s.set_state("test", INVENTORY, None)?;
    assert!(check().is_err());
    Ok(())
}

#[test]
fn clearing_local_data_keeps_disabled_account_and_other_accounts() -> Result<()> {
    let (_tmp, paths, store, folder) = fixture(true)?;
    store.store_body(folder, 1, RAW)?;
    let other = store.upsert_folder("other", "INBOX", Some("/"), Some("inbox"), true)?;
    let book = store.upsert_book("test", "remote", "People")?;
    store.put_card(book, "card", "etag", "test")?;
    for kind in ["password", "dav", "cal", "client_secret"] {
        crate::secrets::set(kind, "test", "saved-secret")?;
        crate::secrets::set(kind, "other", "other-secret")?;
    }
    let original = fs::read_to_string(&paths.config_file)?;
    let inline = original.replace("method='password'", "method='password'\npassword='inline-secret'");
    fs::write(&paths.config_file, inline)?;
    let (_, review) = accounts::Removal::review(&paths, &store, "test")?;
    assert!(review.clear_local_data(&paths)?.is_none());
    let cfg = Config::load(&paths.config_file)?;
    let account = cfg.account("test")?;
    assert!(!account.enabled);
    assert_eq!(account.identities[0].address, "me@example.org");
    assert!(!fs::read_to_string(&paths.config_file)?.contains("inline-secret"));
    assert!(!paths.mail().join("test").exists());
    assert!(store.folder_named("test", "INBOX")?.is_none());
    assert_eq!(store.folder_named("other", "INBOX")?, Some(other));
    assert!(store.cards(None)?.is_empty());
    for kind in ["password", "dav", "cal"] { assert!(crate::secrets::lookup(kind, "test")?.is_none()); }
    assert_eq!(crate::secrets::lookup("client_secret", "test")?.as_deref(), Some("saved-secret"));
    assert_eq!(crate::secrets::lookup("password", "other")?.as_deref(), Some("other-secret"));
    assert!(!recovery_needed(&paths)?);
    Ok(())
}

#[test]
fn clear_local_data_crash_recovery() -> Result<()> {
    if let Some(home) = std::env::var_os("THURN_TEST_CLEAR_HOME") {
        let paths = Paths { config_file: Path::new(&home).join("config.toml"), data_dir: Path::new(&home).join("data") };
        let store = Store::open(&paths)?;
        let (_, review) = accounts::Removal::review(&paths, &store, "test")?;
        review.clear_local_data(&paths)?;
        panic!("clear finished without interruption");
    }
    for step in ["marked", "renamed_for_deletion", "detached", "purged", "index_cleared", "delete_settings", "delete_credentials"] {
        let (tmp, paths, store, folder) = fixture(true)?;
        store.store_body(folder, 1, RAW)?;
        let result = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "accounts::archive_tests::clear_local_data_crash_recovery"])
            .env("THURN_TEST_CLEAR_HOME", tmp.path()).env("THURN_TEST_CRASH_AT", step)
            .env("THURN_HOME", tmp.path()).env("THURN_KEYRING", "0").output()?;
        assert_eq!(result.status.code(), Some(86), "{step}: {}", String::from_utf8_lossy(&result.stderr));
        recover(&paths)?;
        assert!(!recovery_needed(&paths)?, "{step}");
        assert!(!Config::load(&paths.config_file)?.account("test")?.enabled, "{step}");
        assert!(!paths.mail().join("test").exists(), "{step}");
        assert!(store.folder_named("test", "INBOX")?.is_none(), "{step}");
    }
    Ok(())
}

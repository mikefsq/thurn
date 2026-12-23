use crate::{
    Paths, accounts, addressbook, calendar,
    config::{Config, LOCAL_PIM},
    maildir,
    store::{FLAGGED, SEEN, Store, local::*, local_pim::*},
};
use anyhow::Result;
use std::fs;
use thurn_store::model::mail::Target;

fn profile() -> Result<(tempfile::TempDir, Paths, Config)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths {
        data_dir: dir.path().join("data"),
        config_file: dir.path().join("config.toml"),
    };
    let cfg = Config::load_for_setup(&paths.config_file)?;
    Ok((dir, paths, cfg))
}

#[test]
fn purge_and_relocation_protect_an_existing_archive() -> Result<()> {
    let home = tempfile::tempdir()?;
    let paths = Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
    let parent = home.path().join("storage");
    let alias = home.path().join("alias");
    fs::create_dir(&parent)?;
    crate::platform::filesystem::test_link_dir(&parent, &alias)?;
    let archive = parent.join("remote/saved");
    maildir::create(&archive)?;
    fs::write(archive.join("new/original"), b"only copy")?;
    accounts::add_local(&paths, "Local", &archive)?;
    let config = format!("{}\n[[account]]\nname='remote'\nmail_dir='{}'\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='localhost'\nuser='me'\n[account.auth]\nmethod='password'\n", fs::read_to_string(&paths.config_file)?, alias.display());
    fs::write(&paths.config_file, &config)?;
    // A Windows junction may be rejected before the overlap check.
    for error in [
        accounts::remove_account(&paths, "remote", true).unwrap_err(),
        Store::open(&paths).err().unwrap(),
    ] {
        let detail = format!("{error:#}");
        assert!(detail.contains("overlaps") || cfg!(windows) && detail.contains("Unexpected link or device"), "{detail}");
    }
    assert!(overlaps(&archive, &alias.join("remote/saved/not-created"))?);
    assert!(!overlaps(&archive, &alias.join("remote-other"))?);
    assert_eq!(fs::read_to_string(&paths.config_file)?, config);
    assert_eq!(fs::read(archive.join("new/original"))?, b"only copy");
    Ok(())
}

#[test]
fn create_archives_in_new_and_empty_folders() -> Result<()> {
    #[cfg(unix)]
    use std::os::unix::fs::PermissionsExt;
    let home = tempfile::tempdir()?;
    let paths = Paths { config_file: home.path().join("config.toml"), data_dir: home.path().join("data") };
    let new = home.path().join("new archive");
    accounts::create_local(&paths, "Archive", &new)?;
    #[cfg(unix)]
    assert_eq!(fs::metadata(&new)?.permissions().mode() & 0o077, 0);
    let empty = home.path().join("empty");
    fs::create_dir(&empty)?;
    let cfg = accounts::create_local(&paths, "Older", &empty)?;
    let store = Store::open(&paths)?;
    for local in &cfg.local {
        for sub in ["cur", "new", "tmp"] {
            let dir = local.path.join(sub);
            assert!(dir.is_dir());
            #[cfg(unix)]
            assert_eq!(fs::metadata(dir)?.permissions().mode() & 0o077, 0);
        }
        store.scan_local(local)?;
        assert!(store.folder_named(&local.name, "INBOX")?.is_some());
    }
    let config = fs::read(&paths.config_file)?;
    let used = home.path().join("occupied");
    fs::create_dir(&used)?;
    fs::write(used.join("keep"), "original")?;
    assert!(accounts::create_local(&paths, "Other", &used).is_err());
    assert_eq!(fs::read_dir(&used)?.count(), 1);
    assert_eq!(fs::read_to_string(used.join("keep"))?, "original");
    let duplicate = home.path().join("another");
    assert!(accounts::create_local(&paths, "Archive", &duplicate).is_err());
    assert!(!duplicate.exists());
    assert!(accounts::create_local(&paths, "Inside archive", &new.join("child")).is_err());
    assert!(!new.join("child").exists());
    assert_eq!(fs::read(paths.config_file)?, config);
    Ok(())
}

#[test]
fn attached_maildir_is_indexed_in_place_and_detached_without_deletion() -> Result<()> {
    let home = tempfile::tempdir()?;
    let paths = Paths {
        config_file: home.path().join("config.toml"),
        data_dir: home.path().join("data"),
    };
    let root = home.path().canonicalize()?.join("Maildir");
    maildir::create(&root)?;
    maildir::create(&root.join(".Saved"))?;
    let raw=b"From: Test <person@example.org>\r\nSubject: Archive test\r\nMessage-ID: <test@example.org>\r\n\r\nSearchable fixture body";
    fs::write(root.join("new/one"), raw)?;
    fs::write(root.join(crate::maildir::fixture_name(".Saved/cur/keep:2,S")), raw)?;
    assert!(accounts::add_local(&paths, "invalid", home.path()).is_err());
    let cfg = accounts::add_local(&paths, "Local", &root)?;
    let local = &cfg.local[0];
    assert!(accounts::add_local(&paths, "Overlap", &root.join(".Saved")).is_err());
    let s = Store::open(&paths)?;
    assert!(s.scan_local(local)?);
    assert!(!s.scan_local(local)?);
    let fid = s.folder_named(&local.name, "INBOX")?.unwrap();
    let id = s.uids_in(fid)?[0].0;
    assert_eq!(s.load_body(id)?.as_deref(), Some(raw.as_slice()));
    assert_eq!(s.search("Searchable", Some(&[fid]), 10)?.len(), 1);
    assert!(s.uploads(&local.name)?.is_empty());
    s.local_flag(local, id, SEEN, true)?;
    assert!(root.join(crate::maildir::fixture_name("cur/one:2,S")).exists());
    fs::rename(root.join(crate::maildir::fixture_name("cur/one:2,S")), root.join(crate::maildir::fixture_name("cur/one:2,FS")))?;
    s.scan_local(local)?;
    assert_eq!(s.row(id)?.unwrap().flags, SEEN | FLAGGED);
    s.local_move(local, id, &Target::Folder("Saved".into()))?;
    assert_eq!(s.location(id)?.unwrap().folder, "Saved");
    s.local_move(local, id, &Target::Trash)?;
    assert_eq!(s.dir(s.folder_of(id)?.unwrap())?, root.join(".Trash"));
    assert_eq!(s.load_body(id)?.as_deref(), Some(raw.as_slice()));
    s.local_move(local, id, &Target::Trash)?;
    assert!(s.row(id)?.is_none());
    assert!(fs::read_dir(root.join(".Trash/cur"))?.next().is_none());
    let offline = home.path().join("offline");
    fs::rename(&root, &offline)?;
    assert!(s.scan_local(local).is_err());
    assert_eq!(s.selectable_folder_names(&local.name)?.len(), 3);
    fs::rename(&offline, &root)?;
    accounts::remove_account(&paths, &local.name, true)?;
    assert!(Config::load_for_setup(&paths.config_file)?.local.is_empty());
    assert!(s.selectable_folder_names(&local.name)?.is_empty());
    assert_eq!(fs::read(root.join(crate::maildir::fixture_name(".Saved/cur/keep:2,S")))?, raw);
    Ok(())
}

#[test]
fn removing_remote_account_does_not_purge_local_collections() -> Result<()> {
    let (_dir, paths, _) = profile()?;
    std::fs::write(
        &paths.config_file,
        "[[account]]\nname='remote'\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='localhost'\nuser='me'\n[account.auth]\nmethod='password'\n[account.cal]\n[account.dav]\n",
    )?;
    create_calendar(&paths, "Personal", "")?;
    create_book(&paths, "Personal")?;
    let s = Store::open(&paths)?;
    s.upsert_calendar("remote", "/events", "Personal", "", false, false)?;
    s.upsert_book("remote", "/cards", "Personal")?;
    let (cfg, _, _) = crate::accounts::remove_account(&paths, "remote", true)?;
    assert_eq!(s.calendars()?.len(), 1);
    assert_eq!(s.books()?.len(), 1);
    assert!(calendar::visible_calendars(&s, &cfg)?[0].is_local());
    assert_eq!(addressbook::books(&s, &cfg)?[0].account, LOCAL_PIM);
    Ok(())
}

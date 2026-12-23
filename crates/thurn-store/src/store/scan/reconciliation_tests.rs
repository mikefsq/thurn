use crate::store::{*, test_util::*};

#[test]
fn catches_up_with_other_clients() {
    let (mut s, dir) = temp_store("scan");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    for uid in 1..=4 {
        add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
    }
    s.scan("a").unwrap();
    let idir = dir.join("mail/a/INBOX");
    let name = |uid: u32| {
        std::fs::read_dir(idir.join("cur")).unwrap().flatten()
            .map(|e| e.file_name().into_string().unwrap())
            .find(|n| n.contains(&format!(",U={uid}{}", maildir::FLAGS))).unwrap()
    };
    // Simulate an external client flagging, deleting, moving and delivering mail between
    // scans.
    let n1 = name(1);
    std::fs::rename(idir.join("cur").join(&n1), idir.join("cur").join(n1.replace("2,S", "2,FS"))).unwrap();
    std::fs::remove_file(idir.join("cur").join(name(2))).unwrap();
    let n3 = name(3);
    std::fs::copy(idir.join("cur").join(&n3), dir.join(crate::maildir::fixture_name("mail/a/Archive/cur/1701.M1P2.laptop:2,S"))).unwrap();
    std::fs::remove_file(idir.join("cur").join(n3)).unwrap();
    std::fs::write(dir.join("mail/a/Archive/new/1702.M2P2.laptop"), msg(50, "draft")).unwrap();
    // Force distinct timestamps even on coarse filesystems.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

    let c = s.scan("a").unwrap();
    assert_eq!(c.flagged, vec![inbox]);
    assert_eq!(c.deleted, vec![(inbox, "INBOX".to_string(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
    assert_eq!(c.moved, vec![(inbox, "INBOX".to_string(), 3, "Archive".to_string())]);
    let ups = s.uploads("a").unwrap();
    assert_eq!(ups.len(), 1);
    assert!(ups[0].path.ends_with("new/1702.M2P2.laptop"));

    // A stale server listing must preserve an unacknowledged local flag edit.
    let pushes = s.merge_flags(inbox, &[(1, SEEN)], IdentityKind::Imap).unwrap();
    assert_eq!(pushes.iter().map(|(t, a, r)| (t.uid, *a, *r)).collect::<Vec<_>>(), [(1, FLAGGED, 0)]);

    // Adopt the moved file when the destination reports its new UID.
    let retry = s.scan("a").unwrap();
    assert_eq!(retry.moved, c.moved);
    assert_eq!(retry.deleted, c.deleted);
    s.finish_move(s.move_source(inbox, 3, "Archive").unwrap().unwrap()).unwrap();
    let raw3 = msg(3, "m3");
    s.insert_headers(arch, &[parse_header(77, &raw3, Some(1), raw3.len() as u32, SEEN)]).unwrap();
    let rows = s.list(&[arch]).unwrap();
    assert!(rows[0].has_body);
    assert!(std::fs::read_dir(dir.join("mail/a/Archive/cur")).unwrap().flatten()
        .any(|e| e.file_name().to_str().unwrap() == crate::maildir::fixture_name("1701.M1P2.laptop,U=77:2,S")));
    s.forget(inbox, 2).unwrap();
    let c2 = s.scan("a").unwrap();
    assert!(c2.deleted.is_empty() && c2.moved.is_empty() && s.uploads("a").unwrap().len() == 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn pending_move_follows_the_file_until_acknowledgement() {
    let (mut store, dir) = temp_store("move-again");
    let inbox = store.upsert_folder("a", "INBOX", None, None, true).unwrap();
    let first = store.upsert_folder("a", "First", None, None, true).unwrap();
    let second = store.upsert_folder("a", "Second", None, None, true).unwrap();
    for folder in [first, second] {
        store.set_folder_state(folder, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    }
    add(&mut store, inbox, 1, &msg(1, "move twice"), 0);
    let file = maildir::list(&store.dir(inbox).unwrap()).unwrap()[0].rel();
    let path = |folder| store.dir(folder).unwrap().join(&file);
    std::fs::rename(path(inbox), path(first)).unwrap();
    assert_eq!(store.scan("a").unwrap().moved[0].3, "First");
    std::fs::rename(path(first), path(second)).unwrap();
    assert!(store.move_source(inbox, 1, "First").unwrap().is_none());
    let changes = store.scan("a").unwrap();
    assert_eq!(changes.moved, [(inbox, "INBOX".into(), 1, "Second".into())]);
    assert!(changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
    std::fs::rename(path(second), path(inbox)).unwrap();
    let changes = store.scan("a").unwrap();
    assert!(changes.moved.is_empty() && changes.deleted.is_empty() && store.uploads("a").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn unmatched_cache_files_are_held_while_moves_copies_and_new_files_sync() {
    let (mut s, dir) = temp_store("unmatched-cache");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let arch = s.upsert_folder("a", "Archive", Some("/"), None, true).unwrap();
    s.set_folder_state(arch, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    for uid in 1..=3 {
        add(&mut s, inbox, uid, &msg(uid, &format!("m{uid}")), SEEN);
    }
    s.scan("a").unwrap();
    let (idir, adir) = (s.dir(inbox).unwrap(), s.dir(arch).unwrap());
    let file = |uid| maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(uid)).unwrap().rel();
    // Simulate a cached file left behind after a server expunge.
    let stale = file(1);
    s.forget(inbox, 1).unwrap();
    // Preserve download-style names during external moves and copies.
    let (moved, copied) = (file(2), file(3));
    std::fs::rename(idir.join(&moved), adir.join(&moved)).unwrap();
    std::fs::copy(idir.join(&copied), adir.join(&copied)).unwrap();
    std::fs::write(adir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();

    let c = s.scan("a").unwrap();
    assert_eq!(c.moved, [(inbox, "INBOX".into(), 2, "Archive".into())]);
    assert!(c.deleted.is_empty());
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    let mut ups: Vec<_> = s.uploads("a").unwrap().into_iter().map(|u| u.path).collect();
    ups.sort();
    assert_eq!(ups, [adir.join(&copied), adir.join("new/1702.M2P2.laptop")]);
    assert_eq!(std::fs::read(idir.join(&stale)).unwrap(), msg(1, "m1"), "the expunged message's bytes are kept");
    // Warn once and keep the stale file out of the upload queue.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.warnings.is_empty() && c.deleted.is_empty());
    assert_eq!(s.uploads("a").unwrap().len(), 2);
    assert!(idir.join(&stale).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_copy_check_ignores_identical_mail_in_another_account() {
    let (mut s, dir) = temp_store("copy-other-account");
    let a = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let b = s.upsert_folder("b", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let raw = msg(1, "same bytes");
    add(&mut s, a, 1, &raw, SEEN);
    add(&mut s, b, 1, &raw, SEEN);
    s.scan("a").unwrap();
    // Identical UIDs in another account cannot identify the source.
    s.forget(a, 1).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert_eq!(c.warnings.len(), 1, "{:?}", c.warnings);
    assert!(c.warnings[0].contains("no longer on the server"));
    assert!(s.uploads("a").unwrap().is_empty() && c.deleted.is_empty());
    assert_eq!(maildir::list(&s.dir(a).unwrap()).unwrap().len(), 1, "the bytes are kept");
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_missing_maildir_is_not_read_as_deleted_mail() {
    let (mut s, dir) = temp_store("missing-maildir");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, inbox, 1, &msg(1, "kept"), SEEN);
    add(&mut s, inbox, 2, &msg(2, "unseen"), 0);
    assert!(s.scan("a").unwrap().deleted.is_empty());
    let idir = s.dir(inbox).unwrap();
    let (aside, sides) = (dir.join("aside"), ["cur", "new"].map(|sub| idir.join(sub)));
    assert!(maildir::list(&idir).unwrap().iter().any(|e| e.sub == "cur") && maildir::list(&idir).unwrap().iter().any(|e| e.sub == "new"));
    // Check each missing directory before and after refreshing the server listing.
    let gone = [
        idir.clone(),
        sides[0].clone(),
        sides[1].clone(),
        dir.join("mail"),  // Simulate an unmounted mail volume.
        dir.join("mail/a"),
    ];
    for path in gone {
        std::fs::rename(&path, &aside).unwrap();
        s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
        for _ in 0..2 {
            let c = s.scan("a").unwrap();
            assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty(), "{path:?}: {c:?}");
            assert_eq!(s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap(), inbox);
            assert!(!path.exists(), "{path:?}: not recreated empty");
        }
        std::fs::rename(&aside, &path).unwrap();
        let c = s.scan("a").unwrap();
        assert!(c.deleted.is_empty() && c.warnings.is_empty(), "{path:?} back: {c:?}");
        assert_eq!(s.list(&[inbox]).unwrap().len(), 2, "{path:?}: the index is kept");
    }
    // An intact listing can confirm a deletion.
    let e = maildir::list(&idir).unwrap().into_iter().find(|e| e.uid() == Some(2)).unwrap();
    std::fs::remove_file(idir.join(e.rel())).unwrap();
    assert_eq!(s.scan("a").unwrap().deleted, [(inbox, "INBOX".into(), 2, s.ids_for_uids(inbox, &[2]).unwrap()[0])]);
    // An intact empty folder can confirm deletion of its last message.
    for e in maildir::list(&idir).unwrap() {
        std::fs::remove_file(idir.join(e.rel())).unwrap();
    }
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let mut deleted: Vec<_> = s.scan("a").unwrap().deleted.into_iter().map(|d| d.2).collect();
    deleted.sort();
    assert_eq!(deleted, [1, 2]);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_file_renamed_during_the_scan_rolls_the_scan_back() {
    let (mut s, dir) = temp_store("scan-rename");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    add(&mut s, inbox, 1, &msg(1, "legacy partial"), 0);
    add(&mut s, inbox, 2, &msg(2, "kept"), 0);
    s.scan("a").unwrap();
    s.db.execute("UPDATE messages SET body_state = 3, partial_sha256 = NULL WHERE uid = 1", []).unwrap();
    let idir = s.dir(inbox).unwrap();
    std::fs::write(idir.join("new/1702.M2P2.laptop"), msg(50, "new")).unwrap();
    // Simulate flag renames between directory listing and file inspection.
    let listed = maildir::list(&idir).unwrap();
    for e in &listed {
        std::fs::rename(idir.join(e.rel()), idir.join(e.with_flags(SEEN).rel())).unwrap();
    }
    let only_new: Vec<_> = listed.iter().filter(|e| !maildir::is_own_file(e)).cloned().collect();
    for files in [listed, only_new] {
        let mut plan = scan::ScanPlan::default();
        let err = s.inspect_folder(inbox, "INBOX".into(), files, 0, &mut plan)
            .and_then(|()| s.read_deliveries(&mut plan))
            .unwrap_err();
        assert!(err.is::<scan::Changed>(), "{err:#}");
    }
    let count = |sql: &str| s.db.query_row(sql, [], |r| r.get::<_, i64>(0)).unwrap();
    assert_eq!(count("SELECT count(*) FROM pending"), 0, "nothing was queued from the stale listing");
    assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 0);
    // A stable retry must recover the flags and queue the new file exactly once.
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty() && c.moved.is_empty() && c.warnings.is_empty());
    assert_eq!(c.flagged, [inbox]);
    assert_eq!(s.uploads("a").unwrap().len(), 1);
    assert_eq!(count("SELECT count(*) FROM messages WHERE partial_sha256 IS NOT NULL"), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn mass_deletion_is_refused() {
    let (mut s, dir) = temp_store("mass");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    for uid in 1..=60 {
        add(&mut s, f, uid, &msg(uid, "x"), SEEN);
    }
    s.scan("a").unwrap();
    std::fs::remove_dir_all(dir.join("mail/a/INBOX/cur")).unwrap();
    std::fs::create_dir(dir.join("mail/a/INBOX/cur")).unwrap();
    s.db.execute("UPDATE folders SET scan_mtime = 0", []).unwrap();
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty());
    assert_eq!(c.warnings.len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn rebuild_relinks_without_download() {
    let (mut s, dir) = temp_store("rebuild");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let raw = msg(5, "keep me");
    add(&mut s, f, 5, &raw, SEEN);
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    // A scan before the first sync must recognize cached downloads.
    let c = s.scan("a").unwrap();
    assert!(c.deleted.is_empty() && c.moved.is_empty() && s.uploads("a").unwrap().is_empty());
    s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, FLAGGED)]).unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(f).unwrap(), 1);
    assert_eq!(maildir::list(&s.dir(f).unwrap()).unwrap()[0].flags(), FLAGGED);
    assert!(s.merge_flags(f, &[(5, FLAGGED)], IdentityKind::Imap).unwrap().is_empty(), "stale file flags must not be pushed");
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    assert!(s.list(&[f]).unwrap()[0].has_body);
    assert_eq!(s.search("widgets", None, 10).unwrap().len(), 1);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn an_unsubscribed_folder_keeps_its_files_for_when_it_is_subscribed_again() {
    let (mut s, dir) = temp_store("set-aside");
    let inbox = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
    let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
    let gone = s.upsert_folder("a", "Gone", Some("/"), None, true).unwrap();
    let raw = msg(1, "kept");
    add(&mut s, lists, 7, &raw, SEEN);
    add(&mut s, gone, 8, &msg(2, "deleted on the server"), 0);
    let (lists_dir, gone_dir) = (s.dir(lists).unwrap(), s.dir(gone).unwrap());
    // Distinguish an unsubscribed folder from a deleted one.
    s.retain_folders("a", &[inbox], &HashSet::from(["Lists"])).unwrap();
    assert_eq!(s.folders().unwrap().len(), 1);
    assert_eq!(maildir::list(&lists_dir).unwrap().len(), 1, "the unsubscribed folder's file stays");
    assert!(maildir::list(&gone_dir).unwrap().is_empty(), "the deleted folder's file is removed");
    // Reuse the cached file after resubscription.
    let lists = s.upsert_folder("a", "Lists", Some("/"), None, true).unwrap();
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    s.insert_headers(lists, &[parse_header(7, &raw, Some(1), raw.len() as u32, SEEN)]).unwrap();
    s.set_folder_state(lists, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(lists).unwrap(), 1);
    assert!(s.list(&[lists]).unwrap()[0].has_body);
    assert!(s.scan("a").unwrap().deleted.is_empty() && s.uploads("a").unwrap().is_empty());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn reset_matches_adopted_files_without_message_id_by_content() {
    let (mut s, dir) = temp_store("reset-adopted");
    let f = s.upsert_folder("a", "Drafts", None, None, true).unwrap();
    let raw = b"From: me@example.org\r\nSubject: draft\r\n\r\ntext\r\n";
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    std::fs::write(s.dir(f).unwrap().join("new/external"), raw).unwrap();
    s.scan("a").unwrap();
    add(&mut s, f, 1, raw, 0);
    s.reset_folder(f).unwrap();
    let other = b"Subject: other\r\n\r\nother\r\n";
    s.insert_headers(f, &[parse_header(1, other, None, other.len() as u32, 0)]).unwrap();
    assert_eq!(s.relink(f).unwrap(), 0, "a reused UID cannot identify the file");
    s.set_folder_state(f, FolderState { uidvalidity: 2, ..Default::default() }).unwrap();
    s.scan("a").unwrap();
    assert!(s.uploads("a").unwrap().is_empty());
    add(&mut s, f, 2, raw, FLAGGED);
    let files = maildir::list(&s.dir(f).unwrap()).unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(files[0].uid(), Some(2));
    assert_eq!(files[0].flags(), FLAGGED);
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn relink_keeps_messages_sharing_a_message_id() {
    let (mut s, dir) = temp_store("dupid");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let raw = msg(5, "same id");
    add(&mut s, f, 5, &raw, SEEN);
    add(&mut s, f, 6, &raw, SEEN);  // Resends can share a Message-ID across distinct UIDs.
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    s.insert_headers(f, &[parse_header(5, &raw, Some(1), raw.len() as u32, SEEN), parse_header(6, &raw, Some(1), raw.len() as u32, SEEN)])
        .unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    assert_eq!(s.relink(f).unwrap(), 2, "both files linked, neither removed");
    let _ = std::fs::remove_dir_all(dir);
}

/// Recover an interrupted rebuild by relinking cached bytes and dropping obsolete duplicates.
#[test]
fn interrupted_rebuild_heals_on_scan() {
    let (mut s, dir) = temp_store("heal");
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    let (r5, r6) = (msg(5, "five"), msg(6, "six"));
    add(&mut s, f, 5, &r5, SEEN);
    add(&mut s, f, 6, &r6, SEEN);
    drop(s);
    std::fs::remove_file(dir.join("thurn.db")).unwrap();
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    let f = s.upsert_folder("a", "INBOX", Some("/"), None, true).unwrap();
    // Simulate a crash after header sync but before linking cached bodies.
    s.insert_headers(f, &[parse_header(5, &r5, Some(1), r5.len() as u32, SEEN), parse_header(6, &r6, Some(2), r6.len() as u32, SEEN)])
        .unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
    let id6 = s.ids_for_uids(f, &[6]).unwrap()[0];
    s.store_body(f, 6, &r6).unwrap();
    let files = |d: &std::path::Path| std::fs::read_dir(d.join("cur")).map(|r| r.count()).unwrap_or(0) + std::fs::read_dir(d.join("new")).map(|r| r.count()).unwrap_or(0);
    let fdir = s.dir(f).unwrap();
    assert_eq!(files(&fdir), 3, "two old files + one new download");
    let c = s.scan("a").unwrap();
    let up = s.uploads("a").unwrap().len();
    assert!(c.warnings.is_empty() && c.deleted.is_empty() && up == 0, "{:?} deleted {:?} uploads {up}", c.warnings, c.deleted);
    assert_eq!(files(&fdir), 2, "the stale duplicate of 6 is gone");
    assert!(s.list(&[f]).unwrap().iter().all(|r| r.has_body), "5 is linked again");
    let _ = id6;
    let _ = std::fs::remove_dir_all(dir);
}

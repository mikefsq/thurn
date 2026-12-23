use crate::store::{*, test_util::*};

#[test]
fn mail_moves_with_mail_dir() {
    let dir = std::env::temp_dir().join(format!("thurn-test-{}-maildir", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.join("data") };
    std::fs::create_dir_all(&dir).unwrap();
    let cfg = |extra: &str| std::fs::write(&paths.config_file, format!("[[account]]\nname = \"a\"\n{extra}\n[[account.identity]]\naddress = \"a@x.org\"\n[account.imap]\nhost = \"h\"\nuser = \"u\"\n[account.auth]\nmethod = \"password\"\npassword = \"p\"\n")).unwrap();
    cfg("");
    let raw = msg(1, "Kept");
    {
        let s = Store::open(&paths).unwrap();
        let f = s.upsert_folder("a", "INBOX", Some("/"), Some("inbox"), true).unwrap();
        s.insert_headers(f, &[parse_header(1, &raw, None, raw.len() as u32, 0)]).unwrap();
        s.store_body(f, 1, &raw).unwrap();
        assert!(s.dir(f).unwrap().starts_with(dir.join("data/mail")));
    }
    // A relocated mail root must survive reopening.
    let other = dir.join("elsewhere");
    cfg(&format!("mail_dir = {}", toml_edit::value(other.to_str().unwrap())));
    let s = Store::open(&paths).unwrap();
    assert!(!dir.join("data/mail/a").exists(), "moved, not copied");
    assert!(other.join("a/INBOX").is_dir());
    let id = s.search("subject:kept", None, 10).unwrap()[0].id;
    assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
    drop(s);
    cfg("");
    let s = Store::open(&paths).unwrap();
    assert!(dir.join("data/mail/a/INBOX").is_dir() && !other.join("a").exists());
    assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
    // Exercise cross-device copying when a second filesystem is available.
    let shm = std::path::Path::new("/dev/shm").join(format!("thurn-test-{}", std::process::id()));
    if cfg!(unix) && std::fs::create_dir_all(&shm).is_ok() {
        drop(s);
        cfg(&format!("mail_dir = \"{}\"", shm.display()));
        let s = Store::open(&paths).unwrap();
        assert!(!dir.join("data/mail/a").exists() && shm.join("a/INBOX").is_dir());
        assert_eq!(s.load_body(id).unwrap().unwrap(), raw);
        let _ = std::fs::remove_dir_all(&shm);
    }
    let _ = std::fs::remove_dir_all(dir);
}

/// A move of account "a" to another drive, as far as `stage` says, in a
/// fresh store: (store, its folder, the move).
fn interrupted_move(tag: &str) -> (Store, PathBuf, MailMove) {
    let (s, dir) = temp_store(tag);
    let m = MailMove { id: "m1".into(), from: dir.join("old/a"), to: dir.join("new/a"), root: dir.join("new"), placed: false };
    write_tree(&m.from, &[("INBOX/cur/1", "one"), ("Lists/new/2", "two")]);
    s.set_state("a", "mail_root", Some(&dir.join("old").to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&m)).unwrap();
    (s, dir, m)
}

fn write_tree(root: &Path, files: &[(&str, &str)]) {
    for (name, text) in files {
        let path = root.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
}

/// The move ended well: the mail is at the destination and nowhere else.
fn assert_moved(s: &Store, m: &MailMove) {
    assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/1")).unwrap(), "one");
    assert_eq!(std::fs::read_to_string(m.to.join("Lists/new/2")).unwrap(), "two");
    assert!(!m.from.exists(), "the original is removed");
    assert!(!m.to.join(MOVE_MARKER).exists() && !m.staging().exists(), "nothing of the move is left behind");
    assert_eq!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    assert!(s.mail_moves().unwrap().is_empty());
}

#[test]
fn failed_flush_leaves_an_unpublished_copy_and_a_retryable_move() -> Result<()> {
    let (s, dir, m) = interrupted_move("move-flush");
    let err = s.copy_into_place(&m, |_| Err(std::io::Error::other("flush failed"))).unwrap_err();
    assert_eq!(err.to_string(), "flush failed");
    assert!(m.staging().is_dir() && !m.staging().join(MOVE_MARKER).exists());
    assert!(!m.to.exists());
    assert_eq!(std::fs::read(m.from.join("INBOX/cur/1"))?, b"one");
    assert_eq!(s.mail_moves()?.len(), 1);
    s.finish_mail_move("a", m.clone())?;
    assert_moved(&s, &m);
    drop(s);
    std::fs::remove_dir_all(dir)?;
    Ok(())
}

#[test]
fn a_mail_move_to_another_drive_resumes_from_each_place_it_can_stop() {
    // An empty destination is safe to reuse before copying starts.
    let (s, dir, m) = interrupted_move("move-start");
    std::fs::create_dir_all(&m.to).unwrap();
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Restart an interrupted staging copy from its intact source.
    let (s, dir, m) = interrupted_move("move-copying");
    write_tree(&m.staging(), &[("INBOX/cur/1", "on")]);
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // The completion marker survives a crash before the index update.
    let (s, dir, m) = interrupted_move("move-renamed");
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    s.finish_mail_move("a", m.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Simulate a crash after the index switches to the destination.
    let (s, dir, m) = interrupted_move("move-placed");
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&placed)).unwrap();
    s.finish_mail_move("a", placed.clone()).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Resume cleanup even when the original tree has already disappeared.
    for left in [true, false] {
        let (s, dir, m) = interrupted_move("move-cleanup");
        copy_tree(&m.from, &m.to).unwrap();
        std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
        std::fs::remove_dir_all(m.from.join("INBOX")).unwrap();
        if !left {
            std::fs::remove_dir_all(&m.from).unwrap();
        }
        let placed = MailMove { placed: true, ..m.clone() };
        s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
        s.set_mail_move("a", Some(&placed)).unwrap();
        s.finish_mail_move("a", placed).unwrap();
        assert_moved(&s, &m);
        let _ = std::fs::remove_dir_all(dir);
    }
}

#[test]
fn a_mail_move_removes_nothing_unless_the_destination_is_its_own_finished_copy() {
    let untouched = |s: &Store, m: &MailMove| {
        assert_eq!(std::fs::read_to_string(m.from.join("INBOX/cur/1")).unwrap(), "one", "the original stays");
        assert_eq!(std::fs::read_to_string(m.from.join("Lists/new/2")).unwrap(), "two");
        assert_eq!(s.mail_moves().unwrap().len(), 1, "the move stays on record");
    };
    // Preserve unrelated mail at an unmarked destination.
    let (s, dir, m) = interrupted_move("move-foreign");
    write_tree(&m.to, &[("INBOX/cur/9", "someone else's")]);
    assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("other mail at the destination"));
    untouched(&s, &m);
    assert_eq!(std::fs::read_to_string(m.to.join("INBOX/cur/9")).unwrap(), "someone else's");
    assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    let _ = std::fs::remove_dir_all(dir);

    // Reject a completion marker belonging to another move.
    let (s, dir, m) = interrupted_move("move-other-marker");
    write_tree(&m.to, &[(MOVE_MARKER, "m0")]);
    assert!(s.finish_mail_move("a", m.clone()).is_err());
    untouched(&s, &m);
    assert_eq!(move_marker(&m.to).as_deref(), Some("m0"));
    let _ = std::fs::remove_dir_all(dir);

    // The index alone cannot prove the destination copy is complete.
    let (s, dir, m) = interrupted_move("move-unmarked");
    copy_tree(&m.from, &m.to).unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_mail_move("a", Some(&placed)).unwrap();
    assert!(s.finish_mail_move("a", placed).unwrap_err().to_string().contains("Nothing was removed"));
    untouched(&s, &m);
    let _ = std::fs::remove_dir_all(dir);

    // Leave the move pending while the source volume is unavailable.
    let (s, dir, m) = interrupted_move("move-no-source");
    std::fs::remove_dir_all(&m.from).unwrap();
    assert!(s.finish_mail_move("a", m.clone()).unwrap_err().to_string().contains("isn't there"));
    assert_eq!(s.mail_moves().unwrap().len(), 1);
    assert_ne!(s.state("a", "mail_root").unwrap().as_deref(), Some(&*m.root.to_string_lossy()));
    let _ = std::fs::remove_dir_all(dir);
}

/// The copy is in place and recorded; the original is still there.
fn placed_move(tag: &str) -> (Store, PathBuf, MailMove) {
    let (s, dir, m) = interrupted_move(tag);
    copy_tree(&m.from, &m.to).unwrap();
    std::fs::write(m.to.join(MOVE_MARKER), "m1").unwrap();
    let placed = MailMove { placed: true, ..m.clone() };
    s.set_state("a", "mail_root", Some(&m.root.to_string_lossy())).unwrap();
    s.set_mail_move("a", Some(&placed)).unwrap();
    (s, dir, placed)
}

#[test]
fn mail_delivered_to_the_original_after_the_copy_is_not_lost() {
    let (s, dir, m) = placed_move("move-late");
    // Concurrent deliveries and edits must survive source cleanup.
    write_tree(&m.from, &[
        ("INBOX/new/3", "three"),
        ("Late/cur/5", "five"),  // Include folders created after copying began.
        ("Lists/new/2", "changed"),  // Preserve a source file edited since copying.
        ("INBOX/tmp/4", "being written"),
        (crate::maildir::fixture_name("INBOX/cur/1:2,S").as_str(), "one"),  // Match a copied message despite a filename change.
    ]);
    s.finish_mail_move("a", m.clone()).unwrap();
    let read = |p: PathBuf| std::fs::read_to_string(p).unwrap();
    assert_eq!(read(m.to.join("INBOX/new/3")), "three");
    assert_eq!(read(m.to.join("Late/cur/5")), "five");
    assert_eq!(read(m.to.join("INBOX/cur/1")), "one");
    assert_eq!(read(m.to.join("Lists/new/2")), "two");
    assert!(!m.from.join("INBOX/new/3").exists() && !m.from.join("Late").exists() && !m.from.join("INBOX/cur/1").exists());
    assert_eq!(read(m.from.join("Lists/new/2")), "changed", "kept for you to check");
    assert_eq!(read(m.from.join("INBOX/tmp/4")), "being written");
    assert_eq!(read(m.from.join(crate::maildir::fixture_name("INBOX/cur/1:2,S"))), "one");
    assert!(!m.to.join("INBOX/tmp/4").exists() && !m.to.join(crate::maildir::fixture_name("INBOX/cur/1:2,S")).exists());
    assert!(s.mail_moves().unwrap().is_empty() && !m.to.join(MOVE_MARKER).exists());
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn a_cleanup_stopped_midway_carries_late_mail_over_on_the_next_start() {
    let (s, dir, m) = placed_move("move-late-restart");
    write_tree(&m.from, &[("INBOX/new/3", "three"), ("INBOX/new/6", "six")]);
    // Resume after one completed transfer and one partial copy.
    write_tree(&m.to, &[("INBOX/new/3", "three"), ("INBOX/new/.6.thurn-copy", "si")]);
    std::fs::remove_file(m.from.join("INBOX/cur/1")).unwrap();
    drop(s);
    // Simulate a delivery during downtime.
    write_tree(&m.from, &[("Lists/cur/7", "seven")]);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    assert_moved(&s, &m);
    for (file, text) in [("INBOX/new/3", "three"), ("INBOX/new/6", "six"), ("Lists/cur/7", "seven")] {
        assert_eq!(std::fs::read_to_string(m.to.join(file)).unwrap(), text);
    }
    let _ = std::fs::remove_dir_all(dir);
}

#[test]
fn interrupted_mail_move_resumes_on_reopen() {
    let (s, dir, m) = interrupted_move("move-reopen");
    assert_eq!(MailMove::parse(&m.text()).unwrap(), m);
    drop(s);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    let s = Store::open(&paths).unwrap();
    assert_moved(&s, &m);
    let _ = std::fs::remove_dir_all(dir);
}

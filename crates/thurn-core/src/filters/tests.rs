use super::*;
use crate::store::{digest, parse_header};
use std::sync::atomic::{AtomicBool, Ordering};

fn message(i: u32) -> Vec<u8> {
    format!("Subject: Mail {i}\r\nContent-Type: multipart/mixed; boundary=b\r\n\r\n--b\r\nContent-Type: text/plain\r\n\r\nHello\r\n--b\r\nContent-Type: application/octet-stream; name=test.bin\r\nContent-Disposition: attachment; filename=test.bin\r\n\r\nDocument {i}\r\n--b--\r\n").into_bytes()
}

fn mailbox(dir: &Path) -> Result<(Paths, Store, i64, i64, i64)> {
    let paths = Paths {
        config_file: dir.join("config.toml"),
        data_dir: dir.join("data"),
    };
    let mut db = Store::open(&paths)?;
    let mut folder = |account, name| -> Result<i64> {
        let f = db.upsert_folder(account, name, None, None, true)?;
        db.insert_headers(
            f,
            &(1..=6)
                .map(|i| parse_header(i, &message(i), Some(i as i64), 300, 0))
                .collect::<Vec<_>>(),
        )?;
        Ok(f)
    };
    let inbox = folder("first", "INBOX")?;
    let sent = folder("first", "Sent")?;
    let other = folder("second", "INBOX")?;
    Ok((paths, db, inbox, sent, other))
}

#[test]
fn folder_and_account_scans_are_scoped_and_cancellable() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let (_, db, inbox, sent, other) = mailbox(dir.path())?;
    let exe = dir.path().join("scanner");
    std::fs::write(
        &exe,
        "#!/bin/sh\necho start >> \"$0.starts\"\nwhile IFS= read -r f; do echo \"$f: OK\"; done\n",
    )?;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
    let filters = Filters {
        clam: Some(Scanner::Standalone(exe.clone())),
        bogofilter: None,
        wordlist: PathBuf::new(),
    };
    db.store_body(inbox, 1, &message(1))?;
    db.store_body(inbox, 2, &message(2))?;
    db.store_partial(inbox, 3, &message(3))?;
    db.store_body(sent, 4, &message(4))?;
    db.store_body(other, 5, &message(5))?;
    let stop = AtomicBool::new(false);
    let scan = |scope, rescan| filters.scan(&db, scope, rescan, &stop, |_| {});
    let p = scan(ScanScope::Folder(inbox), false)?;
    assert_eq!((p.total, p.scanned), (Some(2), 2));
    assert_eq!(
        std::fs::read_to_string(exe.with_extension("starts"))?,
        "start\n"
    );
    assert_eq!(db.malware_scan(&digest(&message(4)))?, None);
    assert_eq!(scan(ScanScope::Account("first"), false)?.scanned, 1);
    assert_eq!(scan(ScanScope::Account("first"), false)?.scanned, 0);
    let p = filters.scan(&db, ScanScope::Account("first"), true, &stop, |p| {
        if p.scanned == 1 {
            stop.store(true, Ordering::Release);
        }
    })?;
    assert_eq!((p.total, p.scanned), (Some(3), 1));
    stop.store(false, Ordering::Release);
    assert_eq!(scan(ScanScope::Account("first"), true)?.scanned, 3);
    for i in [3, 5, 6] {
        assert_eq!(db.malware_scan(&digest(&message(i)))?, None);
    }
    Ok(())
}

#[test]
#[ignore = "requires a running clamd"]
fn incoming_scans_use_committed_downloads_only() -> Result<()> {
    for mode in ["auto", "daemon", "console", "off"] {
        let dir = tempfile::tempdir()?;
        let (paths, db, inbox, _, _) = mailbox(dir.path())?;
        let cfg: Config = toml::from_str(&format!("[filters]\nvirus='{mode}'\nautoscan=true"))?;
        let (tx, _) = std::sync::mpsc::channel();
        db.store_body(inbox, 1, &message(1))?;
        let engine = crate::sync::Engine::start_with_store(&cfg, &paths, tx, true, &db)?;
        let writer = Store::open(&paths)?;
        let aborted: Result<()> = writer.transaction(|s| {
            s.store_body(inbox, 2, &message(2))?;
            anyhow::bail!("rollback")
        });
        assert!(aborted.is_err());
        writer.store_partial(inbox, 3, &message(3))?;
        writer.store_body(inbox, 4, &message(4))?;
        writer.store_body(inbox, 5, &message(5))?;
        drop(engine);
        for i in 1..=5 {
            let expected = (cfg.filters.scan_incoming() && i >= 4).then_some(None);
            assert_eq!(
                db.malware_scan(&digest(&message(i)))?,
                expected,
                "{mode} {i}"
            );
        }
    }
    Ok(())
}

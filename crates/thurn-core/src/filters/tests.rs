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
    let db = Store::open(&paths)?;
    let folder = |account, name| -> Result<i64> {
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
fn account_rescan_continues_after_file_error() -> Result<()> {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir()?;
    let (_, db, inbox, sent, _) = mailbox(dir.path())?;
    let exe = dir.path().join("scanner");
    std::fs::write(
        &exe,
        r#"#!/bin/sh
echo start >> "$0.starts"
while IFS= read -r file; do
    case "$(cat "$file")" in
        "Document 2") echo "$file: scan failure ERROR";;
        *) echo "$file: OK";;
    esac
done
"#,
    )?;
    std::fs::set_permissions(&exe, std::fs::Permissions::from_mode(0o700))?;
    let filters = Filters {
        clam: Some(Scanner::Standalone(exe.clone())),
        bogofilter: None,
        wordlist: PathBuf::new(),
    };
    db.store_body(inbox, 1, &message(1))?;
    db.store_body(inbox, 2, &message(2))?;
    db.store_body(sent, 3, &message(3))?;
    let hash = digest(&message(2));
    db.record_malware_scan(0, &hash, None)?;
    let mut updates = vec![];
    let p = filters.scan(
        &db,
        ScanScope::Account("first"),
        true,
        &AtomicBool::new(false),
        |p| {
            updates.push((p.scanned, p.failed));
        },
    )?;
    assert_eq!(p.total, Some(3));
    assert_eq!(updates, [(0, 0), (1, 0), (1, 1), (2, 1)]);
    assert_eq!(
        std::fs::read_to_string(exe.with_extension("starts"))?,
        "start\n"
    );
    assert_eq!(db.malware_scan(&hash)?, None);
    for i in [1, 3] {
        assert_eq!(db.malware_scan(&digest(&message(i)))?, Some(None));
    }
    let batch = filters.scan(
        &db,
        ScanScope::Message { id: -1, file: Some(&message(1)), count: 2 },
        true,
        &AtomicBool::new(false),
        |_| {},
    )?;
    assert_eq!(batch.selected, Some(SelectedScan::Clean));
    assert_eq!((batch.scanned, batch.failed), (1, 1));
    // A MIME decoder fallback must never be treated as a clean attachment.
    let malformed = String::from_utf8(message(4))?
        .replace("Document 4", "%%%%")
        .replace(
            "Content-Disposition:",
            "Content-Transfer-Encoding: base64\r\nContent-Disposition:",
        );
    db.store_body(inbox, 4, malformed.as_bytes())?;
    db.store_body(inbox, 5, &message(5))?;
    let retry = filters.scan(
        &db,
        ScanScope::Folder(inbox),
        false,
        &AtomicBool::new(false),
        |_| {},
    )?;
    assert_eq!((retry.total, retry.failed, retry.scanned), (Some(3), 2, 1));
    assert_eq!(db.malware_scan(&digest(malformed.as_bytes()))?, None);
    assert_eq!(db.malware_scan(&digest(&message(5)))?, Some(None));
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

#[test]
fn attachment_access_probes_only_unscanned_mail() -> Result<()> {
    let dir = tempfile::tempdir()?;
    let (_, db, inbox, ..) = mailbox(dir.path())?;
    let raw = message(1);
    db.store_body(inbox, 1, &raw)?;
    let mut cfg: Config = toml::from_str("[filters]\nvirus='daemon'")?;
    assert!(attachment_access_with(&cfg, &db, &raw, || false)? == AttachmentAccess::ConfirmUnscanned);
    assert!(attachment_access_with(&cfg, &db, &raw, || true).is_err());
    let no_probe = || panic!("unexpected scanner probe");
    cfg.filters.virus = ClamMode::Off;
    assert!(attachment_access_with(&cfg, &db, &raw, no_probe)? == AttachmentAccess::Allowed);
    cfg.filters.virus = ClamMode::Daemon;
    db.record_malware_scan(1, &digest(&raw), None)?;
    assert!(attachment_access_with(&cfg, &db, &raw, no_probe)? == AttachmentAccess::Allowed);
    db.record_malware_scan(1, &digest(&raw), Some("infected"))?;
    assert!(attachment_access_with(&cfg, &db, &raw, no_probe).is_err());
    Ok(())
}

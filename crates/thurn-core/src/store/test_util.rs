use super::*;

pub(super) fn temp_store(tag: &str) -> (Store, PathBuf) {
    let dir = std::env::temp_dir().join(format!("thurn-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    (Store::open(&paths).unwrap(), dir)
}

pub(super) fn msg(n: u32, subject: &str) -> Vec<u8> {
    format!(
        "From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: {subject}\r\nMessage-ID: <m{n}@example.com>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\n\r\nbody {n} quarterly widgets\r\n"
    )
    .into_bytes()
}

pub(super) fn add(s: &mut Store, f: i64, uid: u32, raw: &[u8], flags: u8) {
    let h = parse_header(uid, raw, Some(1_700_000_000 + uid as i64), raw.len() as u32, flags);
    s.insert_headers(f, &[h]).unwrap();
    s.store_body(f, uid, raw).unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
}

pub(super) fn followup_store() -> Result<(tempfile::TempDir, Store, i64)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let store = Store::open(&paths)?;
    let f = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    Ok((dir, store, f))
}

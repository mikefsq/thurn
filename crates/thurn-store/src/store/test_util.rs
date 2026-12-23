use super::*;
use crate::config::Config;

pub fn temp_store(tag: &str) -> (Store, PathBuf) {
    let dir = std::env::temp_dir().join(format!("thurn-test-{}-{tag}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let paths = Paths { config_file: dir.join("config.toml"), data_dir: dir.clone() };
    (Store::open(&paths).unwrap(), dir)
}

pub fn msg(n: u32, subject: &str) -> Vec<u8> {
    format!(
        "From: Alice <alice@example.com>\r\nTo: me@example.com\r\nSubject: {subject}\r\nMessage-ID: <m{n}@example.com>\r\nDate: Tue, 1 Dec 2026 10:00:00 +0000\r\n\r\nbody {n} quarterly widgets\r\n"
    )
    .into_bytes()
}

pub fn add(s: &mut Store, f: i64, uid: u32, raw: &[u8], flags: u8) {
    let h = parse_header(uid, raw, Some(1_700_000_000 + uid as i64), raw.len() as u32, flags);
    s.insert_headers(f, &[h]).unwrap();
    s.store_body(f, uid, raw).unwrap();
    s.set_folder_state(f, FolderState { uidvalidity: 1, ..Default::default() }).unwrap();
}

pub fn followup_store() -> Result<(tempfile::TempDir, Store, i64)> {
    let dir = tempfile::tempdir()?;
    let paths = Paths { config_file: dir.path().join("config.toml"), data_dir: dir.path().into() };
    let store = Store::open(&paths)?;
    let f = store.upsert_folder("a", "INBOX", None, Some("inbox"), true)?;
    Ok((dir, store, f))
}

pub const RAW: &[u8] = b"From: a@example.org\r\nSubject: Archive this\r\n\r\nFull text";

/// One account with a complete inbox listing. Local archives use canonical paths.
pub fn archive_profile(pim: bool) -> Result<(tempfile::TempDir, Paths, Store, i64)> {
    // Local archives use canonical paths, including when TMPDIR is a symlink.
    let tmp = tempfile::tempdir_in(std::env::temp_dir().canonicalize()?)?;
    let paths = Paths {
        config_file: tmp.path().join("config.toml"),
        data_dir: tmp.path().join("data"),
    };
    let services = if pim {
        "[account.dav]\n[account.cal]\n"
    } else {
        ""
    };
    std::fs::write(
        &paths.config_file,
        format!(
            "[[account]]\nname='test'\n[[account.identity]]\naddress='me@example.org'\n[account.imap]\nhost='localhost'\nuser='me'\n[account.auth]\nmethod='password'\n{services}"
        ),
    )?;
    let cfg = Config::load(&paths.config_file)?;
    let s = Store::open(&paths)?;
    let f = s.upsert_folder("test", "INBOX", Some("/"), Some("inbox"), true)?;
    s.insert_headers(f, &[parse_header(1, RAW, None, RAW.len() as u32, SEEN)])?;
    s.set_folder_state(
        f,
        FolderState {
            uidvalidity: 1,
            server_exists: 1,
            ..Default::default()
        },
    )?;
    s.record_inventory(&cfg.accounts[0], true, [f].into_iter())?;
    Ok((tmp, paths, s, f))
}

/// Open an older index in place.
pub fn upgrade_schema(store: &mut Store) -> Result<()> { schema::initialize_schema(&mut store.db) }

/// An IMAP account "a" with Inbox, Archive and Trash.
pub fn fixture() -> (tempfile::TempDir, Paths, crate::config::Account, Store, i64, i64) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        // Store::open creates the data directory with the platform's private permissions.
        data_dir: dir.path().join("data"),
        config_file: dir.path().join("config.toml"),
    };
    let config: Config = toml::from_str(
        r#"
        [[account]]
        name = "a"
        [[account.identity]]
        address = "me@example.org"
        [account.imap]
        host = "unused.invalid"
        user = "me"
        [account.auth]
        method = "password"
        password = "unused"
    "#,
    )
    .unwrap();
    let store = Store::open(&paths).unwrap();
    let folder = |name, role| {
        let fid = store.upsert_folder("a", name, None, role, true).unwrap();
        store
            .set_folder_state(
                fid,
                FolderState {
                    uidvalidity: 1,
                    ..Default::default()
                },
            )
            .unwrap();
        fid
    };
    let inbox = folder("INBOX", Some("inbox"));
    let archive = folder("Archive", None);
    folder("Trash", Some("trash"));
    (dir, paths, config.accounts.into_iter().next().unwrap(), store, inbox, archive)
}

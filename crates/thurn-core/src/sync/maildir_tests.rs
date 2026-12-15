use super::*;
use crate::maildir;

#[derive(Default)]
pub(crate) struct Server {
    pub(crate) moves: Vec<(String, u32, String)>,
    pub(crate) message: Vec<u8>,
    uploads: Vec<Vec<u8>>,
    disconnect: bool,
}

impl Remote for Server {
    async fn move_msg(&mut self, from: &str, uid: u32, to: &str) -> Result<()> {
        self.moves.push((from.into(), uid, to.into()));
        if self.moves.len() == 1 {
            anyhow::bail!("injected move failure");
        }
        Ok(())
    }

    async fn append(&mut self, _: &str, raw: &[u8], _: u8, _: i64) -> Result<()> {
        if self.disconnect {
            return Err(async_imap::error::Error::ConnectionLost.into());
        }
        self.uploads.push(raw.into());
        if raw == b"refused" {
            return Err(async_imap::error::Error::No("refused".into()).into());
        }
        Ok(())
    }

    async fn delete_msg(&mut self, _: &str, _: u32) -> Result<()> {
        panic!("unexpected server deletion")
    }
    async fn store_flags(&mut self, _: &str, _: &[u32], _: u8, _: u8) -> Result<()> {
        unreachable!()
    }
    async fn delete_msgs(&mut self, _: &str, _: &[u32]) -> Result<()> {
        unreachable!()
    }
    async fn store_keywords(&mut self, _: &str, _: &[u32], _: &[String], _: &[String]) -> Result<()> {
        unreachable!()
    }
    async fn create_folder(&mut self, _: Option<&str>, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn rename_folder(&mut self, _: &str, _: &str, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn delete_folder(&mut self, _: &str) -> Result<()> {
        unreachable!()
    }
    async fn fetch_message(&mut self, _: &str, _: i64, _: u32) -> Result<Vec<u8>> {
        anyhow::ensure!(!self.message.is_empty(), "unexpected fetch");
        Ok(self.message.clone())
    }
}

pub(crate) fn fixture() -> (tempfile::TempDir, Ctx, Store, i64, i64, mpsc::Receiver<Event>) {
    let dir = tempfile::tempdir().unwrap();
    let paths = Paths {
        data_dir: dir.path().into(),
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
    let (ev, rx) = mpsc::channel();
    let ctx = Ctx {
        #[cfg(all(target_os = "linux", target_env = "gnu"))]
        activity: None,
        network: super::Network::new(true),
        acct: config.accounts.into_iter().next().unwrap(),
        paths,
        ev: ev.into(),
    };
    (dir, ctx, store, inbox, archive, rx)
}

#[tokio::test]
async fn watcher_detects_delivery_under_tmp() -> Result<()> {
    let (_dir, ctx, _store, _, _, _) = fixture();
    let mut paths = ctx.paths;
    paths.data_dir.push("tmp");
    let account = ctx.acct.name.clone();
    let folder = paths.mail().join(maildir::folder_dir(&account, "Lists/Work", Some("/")));
    maildir::create(&folder)?;
    let existing = folder.join("new/cur");
    std::fs::write(&existing, b"original")?;
    let mut cfg: Config = toml::from_str("")?;
    cfg.accounts.push(ctx.acct);
    let (kick, mut kicks) = unbounded_channel();
    let (cmd, _commands) = unbounded_channel();
    let accounts = HashMap::from([(account, Handles { cmd, kick })]);
    let _watcher = watch_maildir(&cfg, &paths, &accounts)?;

    let entry = maildir::new_entry(42, "0123456789abcdef", 42, 0);
    let path = maildir::deliver_download(&folder, &entry, b"download", None)?;
    let second = maildir::new_entry(42, "0123456789abcdef", 43, 0);
    maildir::deliver_download(&folder, &second, b"download", Some(&path))?;
    assert!(tokio::time::timeout(Duration::from_millis(200), kicks.recv()).await.is_err(),
            "our own downloads woke the watcher");

    // A message named "cur" must still report in-place edits.
    std::fs::write(&existing, b"external edit")?;
    assert_eq!(tokio::time::timeout(Duration::from_secs(3), kicks.recv()).await?, Some(Kick::Local));
    while tokio::time::timeout(Duration::from_millis(100), kicks.recv()).await.is_ok() {}

    // External flag changes to a fresh download must wake the watcher immediately.
    maildir::rename(&folder, &entry, &entry.with_flags(store::SEEN))?;
    assert_eq!(tokio::time::timeout(Duration::from_secs(3), kicks.recv()).await?, Some(Kick::Local));
    while tokio::time::timeout(Duration::from_millis(100), kicks.recv()).await.is_ok() {}

    let staged = folder.join("tmp/message");
    std::fs::write(&staged, b"Subject: test\r\n\r\nbody")?;
    assert!(tokio::time::timeout(Duration::from_millis(200), kicks.recv()).await.is_err());
    // A delivered message can itself be named "tmp".
    std::fs::rename(staged, folder.join("new/tmp"))?;
    assert_eq!(tokio::time::timeout(Duration::from_secs(3), kicks.recv()).await?, Some(Kick::Local));
    Ok(())
}

const PARTIAL: &[u8] = b"Message-ID: <partial@example.org>\r\nContent-Type: multipart/mixed; boundary=B\r\n\r\n--B\r\nContent-Type: message/external-body; access-type=x-thurn; size=7\r\n\r\nContent-Type: application/pdf\r\n\r\n--B--\r\n";

#[tokio::test]
async fn plain_move_retries_after_restart_and_preserves_the_partial() {
    let (_dir, ctx, mut store, inbox, archive, _) = fixture();
    let header = |uid| store::parse_header(uid, PARTIAL, None, 1000, 0);
    store.insert_headers(inbox, &[header(7)]).unwrap();
    store.store_partial(inbox, 7, PARTIAL).unwrap();
    let src = store.dir(inbox).unwrap();
    let dest = store.dir(archive).unwrap();
    let file = maildir::list(&src).unwrap().pop().unwrap().rel();
    store.scan("a").unwrap();
    std::fs::rename(src.join(&file), dest.join(&file)).unwrap();

    let mut server = Server::default();
    assert!(push_local(&ctx, &mut server, &mut store).await.is_err());
    assert_eq!(std::fs::read(dest.join(&file)).unwrap(), PARTIAL);
    assert!(store.uploads("a").unwrap().is_empty());
    drop(store);
    let mut store = Store::open(&ctx.paths).unwrap();
    push_local(&ctx, &mut server, &mut store).await.unwrap();
    push_local(&ctx, &mut server, &mut store).await.unwrap();
    assert_eq!(server.moves, vec![("INBOX".into(), 7, "Archive".into()); 2]);
    assert!(server.uploads.is_empty());
    assert!(store.uids(inbox).unwrap().is_empty());
    store.insert_headers(archive, &[header(99)]).unwrap();
    assert_eq!(store.uids(archive).unwrap(), [99]);
    assert_eq!(maildir::list(&dest).unwrap().pop().unwrap().uid(), Some(99));
    assert!(store.is_partial(store.list(&[archive]).unwrap()[0].id).unwrap());
}

#[tokio::test]
async fn rejected_upload_is_held_once_without_blocking_other_files() {
    let (_dir, ctx, mut store, _, archive, events) = fixture();
    let dir = store.dir(archive).unwrap().join("new");
    std::fs::write(dir.join("bad"), b"refused").unwrap();
    std::fs::write(dir.join("good"), b"accepted").unwrap();
    std::fs::write(dir.join("partial"), PARTIAL).unwrap();
    let mut server = Server {
        disconnect: true,
        ..Default::default()
    };
    for _ in 0..3 {
        assert!(push_local(&ctx, &mut server, &mut store).await.is_err());
    }
    server.disconnect = false;
    for _ in 0..5 {
        push_local(&ctx, &mut server, &mut store).await.unwrap();
    }
    assert_eq!(server.uploads.iter().filter(|raw| *raw == b"refused").count(), 3);
    assert_eq!(server.uploads.iter().filter(|raw| *raw == b"accepted").count(), 1);
    assert_eq!(server.uploads.len(), 4);
    let errors: Vec<_> = events
        .try_iter()
        .filter_map(|e| if let Event::Error(s) = e { Some(s) } else { None })
        .collect();
    assert_eq!(errors.iter().filter(|e| e.contains("three failures")).count(), 1);
    assert_eq!(errors.iter().filter(|e| e.contains("attachments")).count(), 1);
    assert!(dir.join("bad").is_file() && dir.join("partial").is_file());
}

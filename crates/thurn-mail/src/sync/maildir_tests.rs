use super::{*, testing::{Server, fixture}};
use crate::maildir;

// Generous: only a broken watcher waits this long. FSEvents can lag 20s
// on a loaded Mac.
const WATCH_WAIT: Duration = Duration::from_secs(60);

struct Watched {
    _guard: Box<dyn Send>,
    folder: std::path::PathBuf,
    kicks: UnboundedReceiver<Kick>,
    spares: std::vec::IntoIter<(std::path::PathBuf, UnboundedReceiver<Kick>)>,
}

impl Watched {
    async fn kick(&mut self) -> Result<Option<Kick>> {
        Ok(tokio::time::timeout(WATCH_WAIT, self.kicks.recv()).await?)
    }

    /// Wait until the watcher has handled every earlier change to "a": add a
    /// folder to an unused spare account and wait for its kick. Native events
    /// arrive in order. macOS ignores folder creation natively, so there the
    /// kick comes from a snapshot pass that checks "a" first.
    async fn settle(&mut self) -> Result<()> {
        let (root, mut kicks) = self.spares.next().context("no spare account left")?;
        maildir::create(&root.join("Barrier"))?;
        tokio::time::timeout(WATCH_WAIT, kicks.recv()).await.context("watcher missed the spare folder")?;
        Ok(())
    }

    fn drain(&mut self) {
        while self.kicks.try_recv().is_ok() {}
    }
}

// Give each operation its own directory and channel. Account "a" is under
// test, spares "b0" and "b1" serve one settle() each.
fn watched_maildir(prepare: impl FnOnce(&std::path::Path) -> std::io::Result<()>) -> Result<Watched> {
    let (dir, ctx, _store, _, _, _) = fixture();
    let mut paths = ctx.paths;
    paths.data_dir.push("tmp");
    let folder = paths.mail().join(maildir::folder_dir("a", "Lists/Work", Some("/")));
    maildir::create(&folder)?;
    prepare(&folder)?;
    // The macOS snapshot vets downloads only in folders active within 2s.
    // A future mtime keeps the folder recent however slow the setup is.
    #[cfg(target_os = "macos")]
    for sub in ["cur", "new"] {
        std::fs::File::open(folder.join(sub))?.set_modified(std::time::SystemTime::now() + Duration::from_secs(3600))?;
    }
    let mut cfg: Config = toml::from_str("")?;
    let mut accounts = HashMap::new();
    let mut receivers = Vec::new();
    for name in ["a", "b0", "b1"] {
        let mut acct = ctx.acct.clone();
        acct.name = name.into();
        let (kick, kicks) = unbounded_channel();
        let (cmd, _commands) = unbounded_channel();
        accounts.insert(acct.name.clone(), Handles { cmd, kick, manual: tokio::sync::watch::channel(()).0 });
        receivers.push((paths.mail().join(acct.maildir_leaf()), kicks));
        cfg.accounts.push(acct);
    }
    let watcher = watch_maildir(&cfg, &paths, &accounts)?;
    let (_, kicks) = receivers.remove(0);
    Ok(Watched { _guard: Box::new((watcher, dir)), folder, kicks, spares: receivers.into_iter() })
}

#[tokio::test]
async fn watcher_ignores_own_downloads() -> Result<()> {
    // Downloads count as ours for 5s only. A slower pass may rightly wake the
    // watcher, so only a check inside that window proves anything.
    for _ in 0..5 {
        let mut w = watched_maildir(|_| Ok(()))?;
        let start = Instant::now();
        let entry = maildir::new_entry(42, "0123456789abcdef", 42, 0);
        let path = maildir::deliver_download(&w.folder, &entry, b"download", None)?;
        let second = maildir::new_entry(42, "0123456789abcdef", 43, 0);
        maildir::deliver_download(&w.folder, &second, b"download", Some(&path))?;
        w.settle().await?;
        let woke = w.kicks.try_recv().is_ok();
        if start.elapsed() < Duration::from_secs(5) {
            assert!(!woke, "our own downloads woke the watcher");
            return Ok(());
        }
    }
    anyhow::bail!("watcher never settled within the 5s download window")
}

#[tokio::test]
async fn watcher_detects_in_place_edit_of_message_named_cur() -> Result<()> {
    // Create the message only once watched. FSEvents can merge a write from
    // before registration with the edit and drop both. The new file also
    // rearms the macOS snapshot recheck of recent files.
    let mut w = watched_maildir(|_| Ok(()))?;
    std::fs::write(w.folder.join("new/cur"), b"original")?;
    w.settle().await?;
    w.drain();
    std::fs::write(w.folder.join("new/cur"), b"external edit")?;
    assert_eq!(w.kick().await.context("Maildir watcher missed the in-place write to new/cur")?, Some(Kick::Local));
    Ok(())
}

#[tokio::test]
async fn watcher_detects_flag_change_on_fresh_download() -> Result<()> {
    let entry = maildir::new_entry(42, "0123456789abcdef", 42, 0);
    // Register the recent download before watching so only the rename can wake us.
    let mut w = watched_maildir(|dir| {
        maildir::deliver_download(dir, &entry, b"download", None)?;
        Ok(())
    })?;
    w.settle().await?;
    w.drain();
    maildir::rename(&w.folder, &entry, &entry.with_flags(store::SEEN))?;
    assert_eq!(w.kick().await?, Some(Kick::Local));
    Ok(())
}

#[tokio::test]
async fn watcher_detects_delivery_under_tmp() -> Result<()> {
    let mut w = watched_maildir(|_| Ok(()))?;
    let staged = w.folder.join("tmp/message");
    std::fs::write(&staged, b"Subject: test\r\n\r\nbody")?;
    w.settle().await?;
    assert!(w.kicks.try_recv().is_err(), "writing to tmp/ woke the watcher");
    // A delivered message can itself be named "tmp".
    std::fs::rename(staged, w.folder.join("new/tmp"))?;
    assert_eq!(w.kick().await?, Some(Kick::Local));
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
async fn refused_move_is_skipped_and_the_rest_still_goes() -> Result<()> {
    let (_dir, ctx, mut store, inbox, archive, _) = fixture();
    for uid in [7, 8] {
        let raw = format!("Subject: {uid}\r\n\r\nbody");
        store.insert_headers(inbox, &[store::parse_header(uid, raw.as_bytes(), None, 20, 0)])?;
        store.store_body(inbox, uid, raw.as_bytes())?;
    }
    store.scan("a")?;
    let (src, dest) = (store.dir(inbox)?, store.dir(archive)?);
    for e in maildir::list(&src)? {
        std::fs::rename(src.join(e.rel()), dest.join(e.rel()))?;
    }
    let mut server = Server { refuse: true, ..Default::default() };
    push_local(&ctx, &mut server, &mut store).await?;
    assert_eq!((server.moves.len(), store.uids(inbox)?.len()), (2, 1));
    push_local(&ctx, &mut server, &mut store).await?;
    assert_eq!((server.moves.len(), store.uids(inbox)?.len()), (3, 0));
    Ok(())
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

async fn delayed_fetch(remote: bool) -> Result<()> {
    let (_dir, ctx, mut store, fid, _, _) = fixture();
    let other = Store::open(&ctx.paths)?;
    let uid = if remote { store.uid_for(fid, "r1")? } else { 7 };
    store.insert_headers(fid, &[store::parse_header(uid, b"Subject: old\r\n\r\n", None, 100, 0)])?;
    let id = store.max_message_id()?;
    let gate = std::sync::Arc::new(tokio::sync::Barrier::new(2));
    let mut server = Server { gate: Some(gate.clone()), message: b"Subject: old\r\n\r\nstale body".to_vec(), ..Default::default() };
    let replace = async {
        gate.wait().await;
        other.delete_uids(fid, &[uid])?;
        if remote {
            other.drop_rid(fid, uid)?;
            assert_eq!(other.uid_for(fid, "r2")?, uid);
        } else {
            other.set_folder_state(fid, FolderState { uidvalidity: 2, ..Default::default() })?;
        }
        other.insert_headers(fid, &[store::parse_header(uid, b"Subject: replacement\r\n\r\n", None, 100, 0)])?;
        gate.wait().await;
        anyhow::Ok(())
    };
    let (result, replaced) = tokio::join!(crate::rules::download(&mut server, &mut store, id), replace);
    replaced?;
    let new = store.max_message_id()?;
    assert_ne!(new, id);
    assert!(store.load_body(new)?.is_none(), "old body landed on the replacement");
    result?;
    Ok(())
}

#[tokio::test]
async fn stale_fetch_after_uid_reuse() -> Result<()> { delayed_fetch(true).await }

#[tokio::test]
async fn folder_recreated_during_select() -> Result<()> { delayed_fetch(false).await }

// A scripted second client has already marked UID 5 deleted. Only a targeted
// UID EXPUNGE is safe. The transcript also catches commands after a failed SELECT.
async fn script(ctx: &Ctx, uidplus: bool, move_cmd: bool, mut reply: impl FnMut(&str) -> Option<String> + Send + 'static)
    -> Result<(Link, tokio::task::JoinHandle<Vec<String>>)> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (client, server) = tokio::io::duplex(4096);
    let transcript = tokio::spawn(async move {
        let mut io = BufReader::new(server);
        let mut commands = vec![];
        loop {
            let mut line = String::new();
            if io.read_line(&mut line).await.unwrap_or(0) == 0 { break; }
            let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
            let text = if cmd.starts_with("LOGIN ") { "OK login".to_owned() } else {
                commands.push(cmd.to_owned());
                let Some(text) = reply(cmd) else { break };
                if text.is_empty() { continue; } // Accept without replying.
                text
            };
            let (data, status) = text.rsplit_once("\r\n").map_or(("", text.as_str()), |(a,b)| (&text[..a.len()+2], b));
            io.get_mut().write_all(format!("{data}{tag} {status}\r\n").as_bytes()).await.unwrap();
        }
        commands
    });
    let client = async_imap::Client::new(Box::new(imap::activity::Watched::new(client)) as Box<dyn imap::Io>);
    let session = client.login("u", "p").await.map_err(|(e, _)| e)?;
    let c = Connected { session, condstore: false, qresync: false, objectid: false, idle: false, move_cmd, uidplus };
    Ok((Link { c, selected: None, epoch: None, object_mailbox: None, acct: ctx.acct.clone(), paths: ctx.paths.clone() }, transcript))
}

#[tokio::test]
async fn verified_poll_skips_search_then_qresync_applies_vanished_and_flags() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _events) = fixture();
    target(&mut db, fid, 5)?;
    target(&mut db, fid, 7)?;
    let state = FolderState { uidvalidity: 11, server_exists: 2, highestmodseq: 8 };
    db.set_folder_state(fid, state)?;
    db.set_state(&ctx.acct.name, &format!("imap.verified.{fid}"), Some("11:8:2:8"))?;
    let mut pass = 0;
    let (mut link, transcript) = script(&ctx, true, true, move |cmd| {
        if cmd.starts_with("SELECT") {
            pass += 1;
            let (n, seq) = if pass == 1 { (2,8) } else { (1,9) };
            return Some(format!("* {n} EXISTS\r\n* OK [UIDVALIDITY 11] epoch\r\n* OK [UIDNEXT 8] next\r\n* OK [HIGHESTMODSEQ {seq}] seq\r\nOK selected"));
        }
        Some(match cmd {
            "ENABLE QRESYNC" => "* ENABLED QRESYNC\r\nOK enabled",
            "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 8 VANISHED)" => "* VANISHED (EARLIER) 1:5\r\n* 1 FETCH (UID 7 FLAGS (\\Seen) MODSEQ (9))\r\nOK fetched",
            _ => "BAD unexpected",
        }.into())
    }).await?;
    link.c.condstore = true;
    link.c.qresync = imap::object_ids::enable_qresync(&mut link.c.session).await?;
    for _ in 0..2 {
        imap_sync::sync_folder(&ctx, &mut link, &mut db, fid, "INBOX", true).await?;
    }
    drop(link);
    let commands = transcript.await?;
    assert_eq!(commands.len(), 4, "{commands:?}");
    assert_eq!(db.uids(fid)?, vec![7]);
    assert_ne!(db.row(db.ids_for_uids(fid, &[7])?[0])?.unwrap().flags & store::SEEN, 0);
    Ok(())
}

#[tokio::test]
async fn verified_flags_only_then_refused_qresync_reconciles_even_on_targeted_poll() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _events) = fixture();
    target(&mut db, fid, 5)?;
    target(&mut db, fid, 7)?;
    db.set_folder_state(fid, FolderState { uidvalidity: 11, server_exists: 2, highestmodseq: 8 })?;
    db.set_state(&ctx.acct.name, &format!("imap.verified.{fid}"), Some("11:8:2:8"))?;
    let mut pass = 0;
    let (mut link, transcript) = script(&ctx, true, true, move |cmd| {
        if cmd.starts_with("SELECT") {
            pass += 1;
            let (n, seq) = if pass == 1 { (2,9) } else { (1,10) };
            return Some(format!("* {n} EXISTS\r\n* OK [UIDVALIDITY 11] epoch\r\n* OK [UIDNEXT 8] next\r\n* OK [HIGHESTMODSEQ {seq}] seq\r\nOK selected"));
        }
        Some(match cmd {
            "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 8)" => "* 1 FETCH (UID 7 FLAGS (\\Seen) MODSEQ (9))\r\nOK fetched",
            "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 9 VANISHED)" => "BAD unsupported",
            "UID SEARCH ALL" => "* SEARCH 7\r\nOK search",
            "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 9)" => "OK fetched",
            _ => "BAD unexpected",
        }.into())
    }).await?;
    link.c.condstore = true;
    link.c.qresync = true;
    imap_sync::sync_folder(&ctx, &mut link, &mut db, fid, "INBOX", true).await?;
    assert_ne!(db.row(db.ids_for_uids(fid, &[7])?[0])?.unwrap().flags & store::SEEN, 0);
    imap_sync::sync_folder(&ctx, &mut link, &mut db, fid, "INBOX", false).await?;
    assert!(!link.c.qresync);
    drop(link);
    let commands = transcript.await?;
    assert_eq!(commands.len(), 6, "{commands:?}");
    assert_eq!(db.uids(fid)?, vec![7]);
    Ok(())
}

#[tokio::test]
async fn refused_or_broken_replies_remove_nothing_cached() -> Result<()> {
    let (_dir, mut ctx, mut db, fid, _, _events) = fixture();
    ctx.acct.sync.headers = Window::All;
    target(&mut db, fid, 5)?;
    target(&mut db, fid, 7)?;
    db.set_folder_state(fid, FolderState { uidvalidity: 1, server_exists: 2, highestmodseq: 0 })?;
    let mut lists = 0;
    let (mut link, _transcript) = script(&ctx, true, true, move |cmd| Some(match cmd.split(' ').next().unwrap() {
        "SELECT" => "* 1 EXISTS\r\n* OK [UIDVALIDITY 1] epoch\r\n* OK [UIDNEXT 8] next\r\nOK selected",
        "LIST" if std::mem::replace(&mut lists, 1) == 1 => "* LIST () \"/\" Archive\r\nOK listed",
        _ => "NO busy",
    }.into())).await?;
    assert!(imap_sync::sync_folder(&ctx, &mut link, &mut db, fid, "INBOX", true).await.is_err());
    // First LIST is refused. Second lists no INBOX.
    for _ in 0..2 {
        assert!(imap_sync::list_folders(&mut link, &mut db, &ctx.acct).await.is_err());
    }
    assert_eq!(db.uids(fid)?, vec![5, 7]);
    Ok(())
}

#[tokio::test]
async fn refused_body_fetch_is_narrowed_and_stays_pending() -> Result<()> {
    let (_dir, mut ctx, mut db, fid, _, _events) = fixture();
    ctx.acct.sync.bodies = Window::All;
    ctx.acct.sync.attachments = crate::config::Attachments::All;
    let (got, refused) = (target(&mut db, fid, 5)?, target(&mut db, fid, 7)?);
    let raw = "Subject: example\r\n\r\nhello";
    let (mut link, transcript) = script(&ctx, true, true, move |cmd| Some(
        if cmd.starts_with("SELECT") { "* 2 EXISTS\r\n* OK [UIDVALIDITY 1] epoch\r\nOK selected".into() }
        else if cmd == "UID FETCH 5 (UID BODY.PEEK[])" { format!("* 1 FETCH (UID 5 BODY[] {{{}}}\r\n{raw})\r\nOK fetched", raw.len()) }
        else { "NO refused".into() }
    )).await?;
    imap_sync::fetch_bodies(&ctx, &mut link, &mut db, fid, "INBOX", &mut OfflineProgress::default()).await?;
    drop(link);
    assert_eq!(transcript.await?.len(), 4);
    assert_eq!(db.pending_body_attempts(got.id, fid, 5)?, None);
    assert_eq!(db.pending_body_attempts(refused.id, fid, 7)?, Some(1));
    Ok(())
}

#[tokio::test]
async fn changed_window_lists_it_once_and_fetches_older_mail() -> Result<()> {
    let (_dir, mut ctx, mut db, fid, _, _events) = fixture();
    ctx.acct.sync.headers = Window::Days(30);
    target(&mut db, fid, 7)?;
    db.set_folder_state(fid, FolderState { uidvalidity: 1, server_exists: 1, highestmodseq: 0 })?;
    db.set_state(&ctx.acct.name, &format!("imap.window.{fid}"), Some("Days(7)"))?;
    let (mut link, transcript) = script(&ctx, true, true, |cmd| Some(
        if cmd.starts_with("SELECT") { "* 2 EXISTS\r\n* OK [UIDVALIDITY 1] epoch\r\n* OK [UIDNEXT 8] next\r\nOK selected" }
        else if cmd.starts_with("UID SEARCH SINCE ") { "* SEARCH 3 7\r\nOK found" }
        else if cmd.starts_with("UID FETCH 3 ") { "* 1 FETCH (UID 3 FLAGS () RFC822.SIZE 20)\r\nOK fetched" }
        else { "OK done" }.into()
    )).await?;
    for _ in 0..2 {
        imap_sync::sync_folder(&ctx, &mut link, &mut db, fid, "INBOX", false).await?;
    }
    drop(link);
    let commands = transcript.await?;
    assert_eq!(commands.iter().filter(|c| c.starts_with("UID SEARCH SINCE ")).count(), 1, "{commands:?}");
    assert_eq!(db.uids(fid)?, vec![3, 7]);
    Ok(())
}

#[tokio::test]
async fn renaming_the_open_folder_never_closes_it() -> Result<()> {
    let (_dir, ctx, _db, _, _, _events) = fixture();
    let (mut link, transcript) = script(&ctx, true, true, |cmd| Some(if cmd.starts_with("SELECT") { selected(1) } else { "OK done".into() })).await?;
    link.select("Old").await?;
    link.rename_folder("Old", "New", "New").await?;
    assert_eq!(link.selected.as_deref(), Some("INBOX"));
    drop(link);
    let commands = transcript.await?;
    assert!(!commands.iter().any(|c| c == "CLOSE"), "{commands:?}");
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn quiet_imap_connection_is_replaced_before_the_next_command() -> Result<()> {
    let (_dir, mut ctx, mut store, fid, _, _events) = fixture();
    let t = target(&mut store, fid, 7)?;
    let (link, transcript) = script(&ctx, true, true, |_| Some("OK done".into())).await?;
    // Closed port: replacement connection fails fast.
    let im = ctx.acct.imap.as_mut().unwrap();
    im.host = "127.0.0.1".into();
    im.port = Some(std::net::TcpListener::bind("127.0.0.1:0")?.local_addr()?.port());
    im.security = crate::config::Security::Plain;
    let (tx, rx) = unbounded_channel();
    let (kick, _receiver) = unbounded_channel();
    let worker = tokio::spawn(interactive(ctx, rx, kick, Some(link)));
    tokio::time::sleep(Duration::from_secs(300)).await;
    tx.send(Cmd::SetFlag { id: t.id, flag: store::SEEN, on: true }).unwrap();
    drop(tx);
    worker.await?;
    assert!(transcript.await?.is_empty());
    Ok(())
}

fn selected(epoch: u32) -> String {
    format!("* 2 EXISTS\r\n* OK [UIDVALIDITY {epoch}] epoch\r\n* 1 FETCH (UID 5 FLAGS (\\Deleted))\r\nOK selected")
}

fn target(store: &mut Store, fid: i64, uid: u32) -> Result<CapturedTarget> {
    store.insert_headers(fid, &[store::parse_header(uid, b"Subject: example\r\n\r\n", None, 20, 0)])?;
    Ok(store.capture(store.ids_for_uids(fid, &[uid])?[0], IdentityKind::Imap)?.unwrap())
}

#[tokio::test]
async fn flag_receipts_require_local_persistence_even_offline() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _events) = fixture();
    let t = target(&mut db, fid, 7)?;
    ctx.network.set_online(false);
    let (tx, rx) = unbounded_channel();
    let (kick, _) = unbounded_channel();
    let (flag, saved) = Cmd::save_flag(t.id, store::FLAGGED, true);
    let (missing, gone) = Cmd::save_flag(t.id + 1, store::FLAGGED, true);
    let (dropped, rejected) = Cmd::save_flag(t.id, store::FLAGGED, false);
    drop(dropped);
    tx.send(flag)?;
    tx.send(missing)?;
    drop(tx);
    interactive::<Link>(ctx, rx, kick, None).await;
    assert!(saved.await);
    assert!(!gone.await);
    assert!(!rejected.await);
    assert_eq!(db.row(t.id)?.unwrap().flags, store::FLAGGED);
    Ok(())
}

#[tokio::test]
async fn preview_receipts_follow_individual_downloads() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, events) = fixture();
    let t = target(&mut db, fid, 7)?;
    db.store_body(fid, 7, b"Subject: example\r\n\r\nCached")?;
    let (tx, rx) = unbounded_channel();
    let (kick, _) = unbounded_channel();
    let (cached, hit) = Cmd::preview(t.id);
    let (missing, gone) = Cmd::preview(t.id + 1);
    tx.send(cached)?;
    tx.send(missing)?;
    drop(tx);
    interactive::<Link>(ctx, rx, kick, None).await;
    assert!(hit.await);
    assert!(!gone.await);
    assert!(matches!(events.try_recv()?, Event::Body(id) if id == t.id));
    Ok(())
}

#[tokio::test]
async fn recreated_folder_blocks_interactive_commands_even_during_select() -> Result<()> {
    for i in 0..4 {
        let (_dir, ctx, mut db, fid, _, events) = fixture();
        let t = target(&mut db, fid, 7)?;
        let mut other = Store::open(&ctx.paths)?;
        let (link, transcript) = script(&ctx, true, true, move |cmd| {
            if cmd.starts_with("SELECT ") {
                if i == 3 {
                    other.delete_uids(fid, &[7]).unwrap();
                    other.set_folder_state(fid, FolderState { uidvalidity: 2, ..Default::default() }).unwrap();
                    target(&mut other, fid, 7).unwrap();
                }
                Some(selected(2))
            } else { Some("OK unexpected".into()) }
        }).await?;
        let (tx, rx) = unbounded_channel();
        let (kick, mut kicks) = unbounded_channel();
        tx.send(match i {
            0 => Cmd::SetFlag { id:t.id, flag:store::SEEN, on:true },
            1 => Cmd::SetKeyword { id:t.id, keyword:"test".into(), on:true },
            2 => Cmd::FetchBody(t.id),
            _ => Cmd::Complete(t.id),
        })?;
        drop(tx);
        interactive(ctx, rx, kick, Some(link)).await;
        let cmds = transcript.await?;
        assert_eq!(cmds.len(), 1, "{cmds:?}");
        assert!(cmds[0].starts_with("SELECT "));
        assert_eq!(kicks.try_recv()?, Kick::Folder("INBOX".into()));
        assert!(events.try_iter().any(|e| matches!(e, Event::Error(_))));
        assert!(db.load_body(db.max_message_id()?)?.is_none());
        if i == 0 { assert_eq!(db.merge_flags(fid, &[], IdentityKind::Imap)?.len(), 1); }
        if i == 1 { assert_eq!(db.merge_keywords(fid, &[], IdentityKind::Imap, |_| true)?.len(), 1); }
    }
    Ok(())
}

#[tokio::test]
async fn tagged_rejection_only_acknowledges_the_successful_store() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _) = fixture();
    let t = target(&mut db, fid, 9)?;
    db.merge_flags(fid, &[(9, store::FLAGGED)], IdentityKind::Imap)?;
    db.set_flag(t.id, store::SEEN, true)?;
    db.set_flag(t.id, store::FLAGGED, false)?;
    let (mut link, transcript) = script(&ctx, true, false, |cmd| Some(
        if cmd.starts_with("SELECT") { selected(1) }
        else if cmd.contains("-FLAGS") { "NO refused".into() } else { "OK changed".into() }
    )).await?;
    let edits = db.merge_flags(fid, &[], IdentityKind::Imap)?;
    assert!(push(&mut link, &mut db, edits, vec![]).await.is_err());
    assert_eq!(db.merge_flags(fid, &[], IdentityKind::Imap)?, [(t, 0, store::FLAGGED)]);
    drop(link);
    assert_eq!(transcript.await?.len(), 3);
    Ok(())
}

#[tokio::test]
async fn single_message_operations_never_expunge_other_deleted_mail() -> Result<()> {
    for (uidplus, move_cmd) in [(false,false),(true,false),(false,true)] {
        let (_dir, ctx, mut db, fid, _, _) = fixture();
        let t = target(&mut db, fid, 9)?;
        let (mut link, transcript) = script(&ctx, uidplus, move_cmd, |cmd| Some(
            if cmd.starts_with("SELECT ") { selected(1) } else { "OK done".into() }
        )).await?;
        if move_cmd {
            link.move_msg(&t, "Archive", true).await?;
        } else {
            assert_eq!(link.delete_msg(&t).await.is_ok(), uidplus);
            if !uidplus { assert!(link.move_msg(&t, "Archive", true).await.is_err()); }
        }
        drop(link);
        let cmds = transcript.await?;
        if move_cmd {
            assert_eq!(cmds.len(), 2);
            assert!(cmds[1].starts_with("UID MOVE 9 "));
        } else if uidplus {
            assert_eq!(&cmds[1..], [r"UID STORE 9 +FLAGS.SILENT (\Deleted)", "UID EXPUNGE 9"]);
        } else { assert!(cmds.is_empty()); }
    }
    Ok(())
}

#[tokio::test]
async fn empty_folder_still_expunges_without_uidplus() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _) = fixture();
    let targets = [target(&mut db, fid, 9)?];
    let (mut link, transcript) = script(&ctx, false, false, |cmd| Some(
        if cmd.starts_with("SELECT ") { selected(1) } else { "OK done".into() }
    )).await?;
    link.delete_msgs(&targets).await?;
    drop(link);
    assert_eq!(transcript.await?.last().unwrap(), "EXPUNGE");
    Ok(())
}

#[tokio::test]
async fn only_confirmed_copyuid_allows_source_removal() -> Result<()> {
    for response in [None, Some("OK missing"), Some("NO refused"), Some("OK [COPYUID 1 8 2] wrong"),
                     Some("OK [COPYUID 1 9 2] copied")] {
        let (_dir, ctx, mut db, fid, _, _) = fixture();
        let t = target(&mut db, fid, 9)?;
        let (mut link, transcript) = script(&ctx, true, false, move |cmd| {
            if cmd.starts_with("SELECT ") { Some(selected(1)) }
            else if cmd.starts_with("UID COPY ") { response.map(str::to_owned) }
            else { Some("OK done".into()) }
        }).await?;
        let success = response.is_some_and(|s| s.ends_with(" copied"));
        let result = link.move_msg(&t, "Archive", true).await;
        assert_eq!(result.is_ok(), success, "{result:?}");
        drop(link);
        let cmds = transcript.await?;
        assert_eq!(cmds[1], "UID COPY 9 \"Archive\"");
        if success {
            assert_eq!(&cmds[2..], [r"UID STORE 9 +FLAGS.SILENT (\Deleted)", "UID EXPUNGE 9"]);
            db.relocate(t.id, db.folder_named("a", "Archive")?.unwrap())?;
            assert!(db.unfinished_copies("a")?.is_empty());
        } else {
            assert_eq!(cmds.len(), 2);
            drop(db);
            let mut db = Store::open(&ctx.paths)?;
            let (mut link, transcript) = script(&ctx, true, false, |_| Some(selected(1))).await?;
            link.recover_moves(&ctx, &mut db).await?;
            assert!(link.move_msg(&t, "Archive", false).await.is_err());
            link.c.move_cmd = true;
            assert!(link.move_msg(&t, "Archive", false).await.is_err());
            assert!(db.still_current(&t)?);
            drop(link);
            assert!(transcript.await?.iter().all(|c| c.starts_with("SELECT")));
        }
    }
    Ok(())
}

#[tokio::test]
async fn restart_verifies_the_copied_destination_before_removing_the_source() -> Result<()> {
    for case in ["present", "absent", "recreated", "copying", "deleted", "rejected"] {
        let (_dir, ctx, mut db, fid, _, _) = fixture();
        let t = target(&mut db, fid, 9)?;
        assert!(db.begin_copy(&t, "Archive", false)?);
        if case != "copying" { db.record_copy(t.id, Some((4, 42)))?; }
        drop(db);
        let mut db = Store::open(&ctx.paths)?;
        let (mut link, transcript) = script(&ctx, true, false, move |cmd| Some(
            if case == "deleted" { "NO unknown mailbox".into() }
            else if cmd == "UID FETCH 42 (UID)" && case == "rejected" { "* 2 FETCH (UID 42)\r\nNO rejected".into() }
            else if cmd.starts_with("SELECT ") && cmd.contains("Archive") { selected(if case == "recreated" { 5 } else { 4 }) }
            else if cmd.starts_with("SELECT ") { selected(1) }
            else if cmd == "UID FETCH 42 (UID)" && case == "present" { "* 2 FETCH (UID 42)\r\nOK done".into() }
            else { "OK done".into() }
        )).await?;
        link.recover_moves(&ctx, &mut db).await?;
        link.recover_moves(&ctx, &mut db).await?;
        assert_eq!(db.still_current(&t)?, case != "present");
        assert!(db.unfinished_copies("a")?.is_empty());
        drop(link);
        let cmds = transcript.await?;
        assert!(!cmds.iter().any(|c| c.contains("COPY")));
        assert_eq!(cmds.iter().filter(|c| c.starts_with("UID STORE")).count(), usize::from(case == "present"));
        assert_eq!(cmds.iter().filter(|c| c.as_str() == "UID EXPUNGE 9").count(), usize::from(case == "present"));
    }
    Ok(())
}

#[tokio::test]
async fn pending_edits_survive_changes_between_command_and_ack() -> Result<()> {
    for case in ["flag", "toggle", "tag", "replace", "disconnect"] {
        let (_dir, ctx, mut db, fid, _, _) = fixture();
        let t = target(&mut db, fid, 9)?;
        let mut other = Store::open(&ctx.paths)?;
        if case == "tag" { db.set_keyword(t.id, "$a", true)?; }
        else { db.set_flag(t.id, store::SEEN, true)?; }
        let mut first = true;
        let (mut link, mut transcript) = script(&ctx, true, false, move |cmd| {
            if cmd.starts_with("SELECT ") { return Some(selected(1)); }
            assert!(cmd.starts_with("UID STORE 9 "));
            if std::mem::take(&mut first) {
                match case {
                    "flag" => other.set_flag(t.id, store::FLAGGED, true).unwrap(),
                    "toggle" => other.set_flag(t.id, store::SEEN, false).unwrap(),
                    "tag" => other.set_keyword(t.id, "$b", true).unwrap(),
                    "replace" => {
                        other.delete_uids(fid, &[9]).unwrap();
                        target(&mut other, fid, 9).unwrap();
                    }
                    _ => return None,
                }
            }
            Some("OK stored".into())
        }).await?;
        let mut commands = Vec::new();
        for round in 0..3 {
            let flags = db.merge_flags(fid, &[], IdentityKind::Imap)?;
            let tags = db.merge_keywords(fid, &[], IdentityKind::Imap, |_| true)?;
            let wanted = round == 0 || round == 1 && case != "replace";
            assert_eq!(flags.len() + tags.len(), usize::from(wanted), "{case}, round {round}");
            if round == 1 && case == "disconnect" {
                let (new, log) = script(&ctx, true, false, |cmd| Some(if cmd.starts_with("SELECT") { selected(1) } else { "OK stored".into() })).await?;
                drop(link);
                commands.extend(transcript.await?);
                link = new;
                transcript = log;
            }
            let result = push(&mut link, &mut db, flags, tags).await;
            assert_eq!(result.is_err(), round == 0 && case == "disconnect");
        }
        drop(link);
        commands.extend(transcript.await?);
        let stores: Vec<_> = commands.iter().filter(|cmd| cmd.starts_with("UID STORE")).collect();
        assert!(stores[0].contains(if case == "tag" { "$a" } else { "\\Seen" }));
        match case {
            "flag" => assert!(stores[1].ends_with("(\\Flagged)")),
            "toggle" => assert!(stores[1].contains("-FLAGS.SILENT (\\Seen)")),
            "tag" => assert!(stores[1].ends_with("($b)")),
            "replace" => assert_eq!(stores.len(), 1),
            _ => assert_eq!(stores[0], stores[1]),
        }
    }
    Ok(())
}

#[tokio::test]
async fn unsupported_local_deletions_keep_the_row_even_in_trash() -> Result<()> {
    for in_trash in [false, true] {
        let (_dir, mut ctx, mut db, inbox, _, events) = fixture();
        let fid = if in_trash { db.special_folder("a", "trash")?.unwrap().0 } else {
            ctx.acct.sync.local_delete = LocalDelete::Expunge;
            inbox
        };
        let t = target(&mut db, fid, 9)?;
        db.store_body(fid, 9, b"Subject: test\r\n\r\ntext")?;
        db.scan("a")?;
        std::fs::remove_file(db.file_path(t.id)?.unwrap())?;
        let (mut link, transcript) = script(&ctx, false, true, |_| Some(selected(1))).await?;
        push_local(&ctx, &mut link, &mut db).await?;
        assert!(db.still_current(&t)?);
        assert!(events.try_iter().any(|e| matches!(e, Event::Error(..))));
        drop(link);
        let cmds = transcript.await?;
        assert_eq!(cmds.len(), 1);
        assert!(cmds[0].starts_with("SELECT "));
    }
    Ok(())
}

#[test]
fn backfill_skips_reused_uids_for_arrivals_and_missing_bodies() -> Result<()> {
    let (_dir, ctx, mut db, fid, _, _) = fixture();
    for uid in 1..=3 { target(&mut db, fid, uid)?; }
    let pending = db.capture_uids(fid, &[1,2,3], IdentityKind::Imap)?;
    db.delete_uids(fid, &[1,2])?;
    let a = target(&mut db, fid, 1)?;
    let b = target(&mut db, fid, 2)?;
    let raw = b"Subject: original\r\n\r\nText";
    store_batch(&ctx.paths, pending, vec![(1,raw.to_vec(),false),(3,raw.to_vec(),false)], false)?;
    for t in [a,b] {
        assert!(db.load_body(t.id)?.is_none());
        assert_eq!(db.pending_body_attempts(t.id, fid, t.uid)?, Some(0));
    }
    assert_eq!(db.load_body(db.ids_for_uids(fid, &[3])?[0])?.unwrap(), raw);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn stalled_store_releases_the_compose_queue() -> Result<()> {
    let (_dir, ctx, mut store, fid, _, events) = fixture();
    store.upsert_folder("a", "Drafts", None, Some("drafts"), true)?;
    let t = target(&mut store, fid, 7)?;
    let (link, transcript) = script(&ctx, true, true, |cmd| {
        if cmd.starts_with("SELECT ") {
            Some(selected(1))
        } else if cmd.starts_with("UID STORE ") {
            Some(String::new())
        } else {
            panic!("unexpected {cmd}")
        }
    })
    .await?;
    let mut cfg: Config = toml::from_str("")?;
    cfg.accounts.push(ctx.acct.clone());
    let draft = crate::compose::Draft::new(&cfg, "a")?;
    let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
    let (kick, _receiver) = tokio::sync::mpsc::unbounded_channel();
    let (reply, saved) = mpsc::channel();
    tx.send(Cmd::SetFlag { id: t.id, flag: store::SEEN, on: true }).unwrap();
    tx.send(Cmd::Compose { draft: Box::new(draft), action: crate::send::ComposeAction::Save, reply }).unwrap();
    drop(tx);
    let start = Instant::now();
    tokio::time::timeout(Duration::from_secs(130), interactive(ctx, rx, kick, Some(link))).await?;
    assert!(start.elapsed() >= Duration::from_secs(120));
    assert!(saved.try_recv()?.unwrap().contains("Drafts"));
    assert!(events.try_iter().any(|e| matches!(e,Event::Status(s) if s.contains("interrupted"))));
    assert_eq!(transcript.await?.len(), 2);
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn once_reports_done_after_a_half_open_connection() -> Result<()> {
    let (_dir, mut ctx, _store, _, _, events) = fixture();
    let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
    let im = ctx.acct.imap.as_mut().unwrap();
    im.host = "127.0.0.1".into();
    im.port = Some(listener.local_addr()?.port());
    im.security = crate::config::Security::Plain;
    let (_kick, rx) = tokio::sync::mpsc::unbounded_channel();
    let start = Instant::now();
    // Blocking accept holds paused time until the connection exists.
    let ((), accepted) = tokio::join!(syncer(ctx, rx, true), tokio::task::spawn_blocking(move || listener.accept()));
    let _peer = accepted??;
    assert_eq!(start.elapsed().as_secs(), 30);
    assert!(events.try_iter().any(|e| matches!(e, Event::Done(_))));
    Ok(())
}

#[tokio::test(start_paused = true)]
async fn interrupted_fetch_never_narrows_or_falls_back_to_full_messages() -> Result<()> {
    let (_dir, ctx, _, _, _, _) = fixture();
    for structures in [true, false] {
        let (mut link, transcript) = script(&ctx, false, false, |_| Some(String::new())).await?;
        let batch = (1..=101).collect::<Vec<_>>();
        let err = if structures {
            link.fetch_structures(&batch).await.err().unwrap()
        } else {
            link.fetch_headers("INBOX", &batch).await.err().unwrap()
        };
        assert!(network::interrupted(&err) && format!("{err:#}").contains("timed out"), "{err:#}");
        drop(link);
        assert_eq!(transcript.await?.len(), 1);
    }
    Ok(())
}

// Exercise the real connection, sync supervisor and IDLE loop. The fake peer
// runs as a blocking task: paused time cannot auto-advance until it goes silent.
#[tokio::test(start_paused = true)]
async fn once_stalled_fetch_and_quiet_idle_use_different_deadlines() -> Result<()> {
    use std::io::{BufRead, Read, Write};
    for idle in [false, true] {
        let (_dir, mut ctx, _, _, _, events) = fixture();
        let listener = std::net::TcpListener::bind("127.0.0.1:0")?;
        let im = ctx.acct.imap.as_mut().unwrap();
        im.host = "127.0.0.1".into();
        im.port = Some(listener.local_addr()?.port());
        im.security = crate::config::Security::Plain;
        let (tx, rx) = unbounded_channel();
        let start = Instant::now();
        let client = async {
            if idle {
                let e = run_idle(&ctx, "INBOX", &tx, &mut 0).await.unwrap_err();
                assert!(network::interrupted(&e), "{e:#}");
            } else {
                syncer(ctx, rx, true).await;
                assert!(events.try_iter().any(|e| matches!(e, Event::Done(_))));
            }
            start.elapsed().as_secs()
        };
        let server = tokio::task::spawn_blocking(move || {
            let mut peer = std::io::BufReader::new(listener.accept()?.0);
            peer.get_mut().write_all(b"* OK hello\r\n")?;
            let mut line = String::new();
            loop {
                line.clear();
                peer.read_line(&mut line)?;
                let (tag, cmd) = line.trim_end().split_once(' ').expect("client disconnected early");
                let data = match cmd.split_whitespace().next().unwrap() {
                    "LOGIN" => "",
                    "CAPABILITY" => "* CAPABILITY IMAP4rev1 IDLE\r\n",
                    "LIST" => "* LIST () \"/\" INBOX\r\n",
                    "LSUB" => "* LSUB () \"/\" INBOX\r\n",
                    "SELECT" => "* 1 EXISTS\r\n* OK [UIDVALIDITY 1] valid\r\n",
                    "UID" if cmd.starts_with("UID SEARCH") => "* SEARCH 1\r\n",
                    "UID" if cmd.starts_with("UID FETCH") && !idle => break,
                    "IDLE" if idle => break,
                    _ => panic!("unexpected {cmd}"),
                };
                // Queue the IDLE continuation with SELECT, so no reply is in
                // flight once the peer goes silent and time may advance.
                let more = if idle && cmd.starts_with("SELECT") { "+ accepted\r\n" } else { "" };
                peer.get_mut().write_all(format!("{data}{tag} OK done\r\n{more}").as_bytes())?;
            }
            anyhow::Ok(peer)
        });
        let (elapsed, peer) = tokio::join!(client, server);
        let mut peer = peer??;
        // The FETCH and DONE timers start while time is still frozen.
        let expected = if idle { 1620 } else { 120 };
        assert_eq!(elapsed, expected, "idle={idle}");
        // The client has finished, so its DONE and EOF are already queued.
        let rest = tokio::task::spawn_blocking(move || {
            let mut rest = String::new();
            peer.read_to_string(&mut rest).map(|_| rest)
        }).await??;
        assert_eq!(rest, if idle { "DONE\r\n" } else { "" });
    }
    Ok(())
}

#[test]
fn delayed_network_recovery_reconnects_with_bounded_attempts() -> Result<()> {
    crate::sync::loopback_test(async {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let (_dir, mut ctx, _store, _, _, events) = fixture();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
        let im = ctx.acct.imap.as_mut().unwrap();
        im.host = "127.0.0.1".into();
        im.port = Some(listener.local_addr()?.port());
        im.security = crate::config::Security::Plain;
        let (_tx, rx) = unbounded_channel();
        let start = Instant::now();
        let worker = tokio::spawn(syncer(ctx, rx, false));
        // Drop connections for the first ten minutes. Only the seventh attempt can succeed.
        for second in [0, 15, 45, 105, 225, 465] {
            drop(tokio::time::timeout(Duration::from_secs(250), listener.accept()).await??);
            assert_eq!(start.elapsed().as_secs(), second);
        }
        let mut peer = BufReader::new(tokio::time::timeout(Duration::from_secs(490), listener.accept()).await??.0);
        assert_eq!(start.elapsed().as_secs(), 945);
        tokio::time::resume();
        peer.get_mut().write_all(b"* OK recovered\r\n").await?;
        let server = async {
            let mut line = String::new();
            loop {
                line.clear();
                peer.read_line(&mut line).await.unwrap();
                let (tag, cmd) = line.trim_end().split_once(' ').unwrap();
                let data = match cmd.split_whitespace().next().unwrap() {
                    "LOGIN" | "LSUB" | "SELECT" => "",
                    "LIST" => "* LIST () \"/\" INBOX\r\n",
                    "CAPABILITY" => "* CAPABILITY IMAP4rev1\r\n",
                    _ => panic!("unexpected {cmd}"),
                };
                peer.get_mut().write_all(format!("{data}{tag} OK done\r\n").as_bytes()).await.unwrap();
            }
        };
        tokio::select! {
            _ = server => unreachable!(),
            // Real time again: generous for a loaded runner.
            _ = tokio::time::sleep(Duration::from_secs(60)) => panic!("no folder refresh after recovery"),
            _ = async {
                while !events.try_iter().any(|e| matches!(e, Event::Folders)) {
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
            } => worker.abort(),
        }
        Ok(())
    })
}

async fn syncer(ctx: Ctx, rx: UnboundedReceiver<Kick>, once: bool) {
    let (_check, manual) = tokio::sync::watch::channel(());
    supervise::syncer(ctx, rx, once, manual).await;
}

#[test]
fn retired_id_frees_its_name_for_a_new_folder() -> Result<()> {
    let (_dir, ctx, store, _, _, _) = fixture();
    let mirror = |rid| mirror_folders(&ctx.acct, &store, [(rid,"Reuse",None)].into_iter(), &Default::default());
    let first = mirror("old")?[0].unwrap();
    store.insert_headers(first, &[store::parse_header(1, b"Subject: old\r\n\r\n", None, 20, 0)])?;
    let next = mirror("new")?[0].unwrap();
    assert!(store.uids(next)?.is_empty());
    assert_eq!(store.remote_folders("a")?, [(next,"Reuse".into(),"new".into())]);
    Ok(())
}

#[test]
fn colliding_paths_are_rejected() {
    let (_dir, ctx, store, _, _, _) = fixture();
    let before = store.remote_folders("a").unwrap();
    let err = mirror_folders(&ctx.acct, &store, [("one","same",None),("two","same",None)].into_iter(), &Default::default()).unwrap_err();
    assert!(err.to_string().contains("same Maildir"));
    assert_eq!(store.remote_folders("a").unwrap(), before);
}

#[tokio::test]
async fn imap_interactive_reconnects_once_after_a_failed_store() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (_dir, mut ctx, mut store, fid, _, events) = fixture();
    let t = target(&mut store, fid, 7)?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let im = ctx.acct.imap.as_mut().unwrap();
    im.host = "127.0.0.1".into();
    im.port = Some(listener.local_addr()?.port());
    im.security = crate::config::Security::Plain;
    let (tx, rx) = unbounded_channel();
    let (kick, _recv) = unbounded_channel();
    tx.send(Cmd::SetFlag { id:t.id, flag:store::SEEN, on:true }).unwrap();
    drop(tx);
    let server = async {
        for reply in ["NO try again", "OK stored"] {
            let mut peer = BufReader::new(listener.accept().await?.0);
            peer.get_mut().write_all(b"* OK hello\r\n").await?;
            loop {
                let mut line = String::new();
                peer.read_line(&mut line).await?;
                let (tag,cmd) = line.trim_end().split_once(' ').unwrap();
                let data = match cmd.split_whitespace().next().unwrap() {
                    "LOGIN" => "",
                    "CAPABILITY" => "* CAPABILITY IMAP4rev1\r\n",
                    "SELECT" => "* 1 EXISTS\r\n* OK [UIDVALIDITY 1] valid\r\n",
                    "UID" if cmd.starts_with("UID STORE ") => {
                        peer.get_mut().write_all(format!("{tag} {reply}\r\n").as_bytes()).await?;
                        break;
                    }
                    _ => panic!("unexpected {cmd}")
                };
                peer.get_mut().write_all(format!("{data}{tag} OK done\r\n").as_bytes()).await?;
            }
        }
        Ok::<_,anyhow::Error>(())
    };
    let (_,result) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(interactive::<Link>(ctx,rx,kick,None),server)
    }).await?;
    result?;
    assert!(!events.try_iter().any(|e| matches!(e, Event::Error(_))));
    assert_eq!(store.row(t.id)?.unwrap().flags & store::SEEN, store::SEEN);
    Ok(())
}

#[test]
fn private_logs_keep_mail_locations_out_of_diagnostics() -> anyhow::Result<()> {
    use crate::{config::LogPrefs, logging, sync::Event};
    use std::fs;
    // Install the actual process-wide file logger in an isolated child.
    if std::env::var_os("THURN_LOCATION_LOG_CHILD").is_none() {
        let status = std::process::Command::new(std::env::current_exe()?)
            .args(["--exact", "sync::maildir_tests::private_logs_keep_mail_locations_out_of_diagnostics"])
            .env("THURN_LOCATION_LOG_CHILD", "1").env("THURN_LOG", "trace").status()?;
        assert!(status.success());
        return Ok(());
    }
    let (dir, ctx, _db, _, _, events) = crate::sync::testing::fixture();
    let path = logging::init(&ctx.paths)?;
    let from = dir.path().join("Mallory Example");
    let to = dir.path().join("Confidential Projects");
    let file = "Acquisition Notes.eml";
    fs::create_dir(&from)?;
    fs::create_dir(&to)?;
    fs::write(from.join(file), "original")?;
    fs::write(to.join(file), "different")?;
    let folder = "Clients/Project Étoile: “Review”";
    let emit = || -> anyhow::Result<()> {
        assert_eq!(crate::store::mail_move::retire_tree(&from, &to)?, 1);
        ctx.folder_status(folder, "headers 3/5");
        assert!(matches!(events.try_recv()?, Event::Status(msg) if msg.contains(folder)));
        log::debug!(account = "Personal account", folder; "Folder synced in 0.3s");
        log::warn!(detail = "selecting Private Meeting password=never-visible"; "Connection failed");
        log::warn!(imap_error = "unknown mailbox Private Meeting"; "Headers failed, retrying in pieces");
        log::logger().flush();
        Ok(())
    };
    emit()?;
    let private = fs::read_to_string(&path)?;
    for name in ["Mallory", "Confidential", "Acquisition", "Clients", "Étoile", "Review",
                 "Private Meeting", "Personal account", "never-visible"] {
        assert!(!private.contains(name), "{name}");
    }
    assert!(private.contains("Unreadable IMAP response [reference "));
    assert!(private.contains("[source_path ") && private.contains("[destination_path "));
    assert!(private.contains("headers 3/5") && private.contains("Folder synced in 0.3s"));
    assert_eq!(private.matches(&format!("[folder {}]", logging::request_ref(folder))).count(), 2);
    logging::configure(&LogPrefs { level: None, redact: Some(false) });
    emit()?;
    let detailed = fs::read_to_string(path)?;
    assert!(detailed.contains(folder) && detailed.contains("Mallory Example") && detailed.contains(file));
    assert!(detailed.contains("Private Meeting") && !detailed.contains("never-visible"));
    Ok(())
}

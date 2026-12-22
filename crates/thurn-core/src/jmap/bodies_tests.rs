use super::*;
use crate::jmap::test_support::*;

#[tokio::test]
async fn interactive_fetch_reuses_the_downloader() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let (_dir, mut ctx, store, folder, _, _) = crate::sync::maildir_tests::fixture();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/d/{{blobId}}", listener.local_addr()?);
    let port = fake_jmap(|method, args| {
        assert_eq!(method, "Email/get");
        let id = &args["ids"][0];
        Ok(json!({"accountId":"a","state":"s","list":[{"id":id,"blobId":id}],"notFound":[]}))
    }).await;
    ctx.acct = account(port);
    store.set_folder_remote(folder, "inbox")?;
    let mut remote = JmapRemote::connect(&ctx.acct, &ctx.paths).await?;
    remote.downloader.client.mock_transfer("downloadUrl", &url, 1);
    let server = async {
        // Accept exactly one socket. Rebuilding the client per command times out.
        let mut peer = BufReader::new(listener.accept().await?.0);
        for id in ["first", "second"] {
            let mut line = String::new();
            peer.read_line(&mut line).await?;
            assert!(line.starts_with(&format!("GET /d/{id} ")), "{line}");
            loop {
                line.clear();
                if peer.read_line(&mut line).await? <= 2 { break; }
            }
            peer.get_mut().write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\n\r\nbody").await?;
        }
        Ok::<_,anyhow::Error>(())
    };
    let client = async {
        for id in ["first", "second"] {
            let uid = store.uid_for(folder, id)?;
            store.insert_headers(folder, &[store::parse_header(uid, b"Subject: test\r\n\r\n", None, 4, 0)])?;
            let target = store.capture(store.ids_for_uids(folder, &[uid])?[0], IdentityKind::Remote)?.unwrap();
            assert_eq!(remote.fetch_message(&target).await?, b"body");
        }
        Ok::<_,anyhow::Error>(())
    };
    tokio::time::timeout(Duration::from_secs(6), async { tokio::try_join!(server, client) }).await??;
    Ok(())
}

#[tokio::test]
async fn blob_timeout_resets_on_progress_and_reports_stalled_transfers() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    let idle = Duration::from_millis(600);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let port = listener.local_addr()?.port();
    let mock = fake_jmap(|_, _| unreachable!()).await;
    let client = session_with_credentials(&account(mock), Credentials::bearer("test")).await?;
    client.mock_transfer("downloadUrl", &format!("http://127.0.0.1:{port}/{{blobId}}"), 1);
    let dl = Downloader {
        http: Downloader::http_client("http://127.0.0.1", Default::default(), idle)?,
        client: Arc::new(client),
    };
    // One socket per request. A pooled socket closed by the previous handler breaks the next request.
    let server = tokio::spawn(async move {
        for _ in 0..3 {
            let (mut socket, _) = listener.accept().await.unwrap();
            tokio::spawn(async move {
                let mut request = String::new();
                BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
                if request.starts_with("GET /slow ") {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\n")
                        .await
                        .unwrap();
                    for _ in 0..8 {
                        sleep(idle / 5).await;
                        socket.write_all(b"x").await.unwrap();
                    }
                } else if request.starts_with("GET /stalled ") {
                    socket
                        .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\nConnection: close\r\n\r\nabc")
                        .await
                        .unwrap();
                    // Keep the connection open until the client's read timer fires.
                    sleep(idle * 2).await;
                } else {
                    assert!(request.starts_with("GET /headers "));
                    sleep(idle * 2).await;
                }
            });
        }
    });

    assert_eq!(dl.get("slow").await?, b"xxxxxxxx");
    let stalled = dl.get("stalled").await.unwrap_err();
    assert!(crate::sync::network::interrupted(&stalled), "{stalled:#}");
    let progress = stalled.to_string();
    assert!(progress.contains("3 of 8 bytes"), "{progress}");
    let seconds: f64 = progress
        .split(", ")
        .nth(1)
        .unwrap()
        .split_once("s since last body data")
        .unwrap()
        .0
        .parse()?;
    assert!(seconds >= idle.as_secs_f64(), "{progress}");
    let headers = dl.get("headers").await.unwrap_err();
    assert!(crate::sync::network::interrupted(&headers), "{headers:#}");
    assert!(
        headers.to_string().contains("0 body bytes received"),
        "{headers:#}"
    );
    server.await?;
    Ok(())
}

#[tokio::test]
async fn slow_download_allows_another_page_and_survives_a_push() -> Result<()> {
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::time::timeout;
    let (_dir, mut ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
    let port = fake_jmap(|method, args| {
        assert_eq!(method, "Email/get");
        let list: Vec<_> = args["ids"].as_array().unwrap().iter()
            .map(|id| json!({"id":id,"blobId":id})).collect();
        Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
    }).await;
    ctx.acct = account(port);
    ctx.acct.sync.bodies = Window::All;
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    client.mock_transfer("downloadUrl", &format!("http://{}/{{blobId}}", listener.local_addr()?), 2);
    let dl = Downloader::new(&client)?;
    let (kick, mut kicks) = tokio::sync::mpsc::unbounded_channel();
    let (release, released) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let mut slow = None;
        let mut requests = HashSet::new();
        while requests.len() < BODY_BATCH + 1 {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut request = String::new();
            BufReader::new(&mut socket).read_line(&mut request).await.unwrap();
            let path = request.split_whitespace().nth(1).unwrap().to_owned();
            assert!(requests.insert(path.clone()), "duplicate request for {path}");
            if path == "/0" {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 8\r\n\r\nabc").await.unwrap();
                slow = Some(socket);
            } else {
                socket.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 4\r\nConnection: close\r\n\r\nfast").await.unwrap();
            }
        }
        kick.send(Kick::Local).unwrap();
        kick.send(Kick::All).unwrap();
        released.await.unwrap();
        slow.unwrap().write_all(b"defgh").await.unwrap();
    });
    let mut headers = Vec::new();
    for index in 0..=BODY_BATCH {
        let uid = store.uid_for(inbox, &index.to_string())?;
        let time = (BODY_BATCH - index) as i64;
        headers.push(store::parse_header(uid, b"Subject: test\r\n\r\n", Some(time), 8, 0));
    }
    store.insert_headers(inbox, &headers)?;
    let mut queue = Backfill::default();
    let limit = Duration::from_secs(15);
    let first = fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue);
    assert_eq!(timeout(limit, first).await??, BODY_BATCH);
    assert_eq!(queue.active.len(), 1);
    let deadline = Instant::now() + limit;
    let mut local = false;
    tokio::select! {
        wake = wait_for_check(&mut kicks, &mut local, deadline, deadline) => assert!(wake),
        result = fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue) =>
            panic!("stalled transfer finished before release: {result:?}"),
    }
    assert!(local);
    assert!(Instant::now() < deadline, "the last page waited on the slow message");
    release.send(()).unwrap();
    timeout(limit, fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue)).await??;
    server.await?;
    assert!(queue.active.is_empty());
    assert_eq!(store.body_count(inbox, None, 8, false)?, 0);
    let slow = store.ids_for_uids(inbox, &[headers[0].uid])?[0];
    assert_eq!(store.load_body(slow)?.unwrap(), b"abcdefgh");
    Ok(())
}

#[test]
fn late_download_cannot_replace_an_interactive_fetch_or_reused_uid() -> Result<()> {
    let (_dir, ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
    let header = || store::parse_header(1, b"Subject: test\r\n\r\n", None, 8, 0);
    store.insert_headers(inbox, &[header()])?;
    let message = store.ids_for_uids(inbox, &[1])?[0];
    let target = store.capture(message, IdentityKind::Imap)?.unwrap();
    let late = || DownloadedBody { target: target.clone(), blob: "old".into(), result: Ok(b"old".to_vec()) };
    let mut queue = Backfill::default();
    store.store_body(inbox, 1, b"complete")?;
    queue.save(&ctx, &mut store, inbox, "INBOX", late(), true)?;
    assert_eq!(store.load_body(message)?.unwrap(), b"complete");
    store.delete_uids(inbox, &[1])?;
    store.insert_headers(inbox, &[header()])?;
    assert_eq!(crate::sync::body_batch::record_failure(&store, &target)?, None);
    queue.save(&ctx, &mut store, inbox, "INBOX", late(), false)?;
    queue.ready.commit(&ctx, &store, inbox, "INBOX", &mut queue.progress)?;
    assert_eq!(store.downloads_due(inbox, None, 8, 1, false)?.into_iter().map(|(uid, _, size)| (uid, size)).collect::<Vec<_>>(), [(1, 8)]);
    Ok(())
}

#[tokio::test]
async fn full_retention_replaces_a_partial_message_in_place() -> Result<()> {
    let (_dir, mut ctx, mut store, inbox, _, _events) = crate::sync::maildir_tests::fixture();
    let port = fake_jmap(|method, _| match method {
        "Email/get" => Ok(json!({"accountId":"a","state":"s","list":[{"id":"one","blobId":"whole"}],"notFound":[]})),
        "Blob/get" => Ok(json!("Subject: cached\r\n\r\nwhole message")),
        _ => Err("unknownMethod"),
    }).await;
    ctx.acct = account(port);
    ctx.acct.sync.bodies = Window::All;
    ctx.acct.sync.attachments = crate::config::Attachments::All;
    store.set_folder_remote(inbox, "inbox")?;
    let uid = store.uid_for(inbox, "one")?;
    store.insert_headers(inbox, &[store::parse_header(uid, b"Subject: cached\r\n\r\n", None, 42, 0)])?;
    store.store_partial(inbox, uid, b"Subject: cached\r\n\r\npartial")?;
    let message = store.ids_for_uids(inbox, &[uid])?[0];
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let dl = Downloader::new(&client)?;
    let mut queue = Backfill::default();
    assert_eq!(fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?, 1);
    assert!(store.load_complete_body(message)?.unwrap().ends_with(b"whole message"));
    assert_eq!(crate::maildir::list(&store.dir(inbox)?)?.len(), 1);
    Ok(())
}

#[tokio::test]
async fn failed_blob_is_deferred_individually_and_can_be_opened_immediately() -> Result<()> {
    use std::sync::{Arc, Mutex};
    let (_dir, mut ctx, mut store, inbox, _, events) = crate::sync::maildir_tests::fixture();
    let mut queue = Backfill::default();
    let requests = Arc::new(Mutex::new(Vec::new()));
    let log = requests.clone();
    let port = fake_jmap(move |method, args| match method {
        "Email/get" => {
            let list: Vec<_> = args["ids"]
                .as_array()
                .unwrap()
                .iter()
                .map(|id| json!({"id":id,"blobId":id}))
                .collect();
            Ok(json!({"accountId":"a","state":"s","list":list,"notFound":[]}))
        }
        "Blob/get" => {
            let mut requests = log.lock().unwrap();
            let first = !requests.contains(args);
            requests.push(args.clone());
            if first && matches!(args.as_str(), Some("bad" | "scheduled")) {
                Err("503 Service Unavailable")
            } else {
                Ok(json!("Subject: cached\r\n\r\nbody"))
            }
        }
        _ => Err("unknownMethod"),
    })
    .await;
    ctx.acct = account(port);
    ctx.acct.sync.bodies = Window::All;
    store.set_folder_remote(inbox, "inbox")?;
    let header = |uid| store::parse_header(uid, b"Subject: header\r\n\r\n", None, 42, 0);
    let good = store.uid_for(inbox, "good")?;
    let bad = store.uid_for(inbox, "bad")?;
    let scheduled = store.uid_for(inbox, "scheduled")?;
    store.insert_headers(inbox, &[header(good), header(bad), header(scheduled)])?;
    let client = connect(&ctx.acct, &ctx.paths).await?;
    let dl = Downloader::new(&client)?;
    assert_eq!(
        fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
        3
    );
    assert!(events.try_iter().any(|event| matches!(event, Event::Status(s) if s.contains("0 of 3 messages processed (3 remaining)"))));
    assert_eq!(store.body_count(inbox, None, 41, false)?, 0);
    assert_eq!(store.body_count(inbox, Some(i64::MAX), 42, false)?, 0);
    assert_eq!(store.body_count(inbox, None, 42, false)?, 2);
    drop(store);
    let mut store = Store::open(&ctx.paths)?;
    assert_eq!(store.body_count(inbox, None, i64::MAX as u64, false)?, 2);
    assert!(store.downloads_due(inbox, None, i64::MAX as u64, 20, false)?.is_empty());
    assert_eq!(store.body_retry_status(inbox, None, 42, false)?.1, 2);
    assert_eq!(
        fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
        0
    );
    let later = store.uid_for(inbox, "later")?;
    store.insert_headers(inbox, &[header(later)])?;
    assert_eq!(
        fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
        1
    );
    let raw = JmapRemote::connect(&ctx.acct, &ctx.paths)
        .await?
        .fetch_message(&store.capture(store.ids_for_uids(inbox, &[bad])?[0], IdentityKind::Remote)?.unwrap())
        .await?;
    store.store_body(inbox, bad, &raw)?;
    let db = rusqlite::Connection::open(ctx.paths.db())?;
    assert_eq!(
        db.execute("UPDATE jmap_body_retries SET retry_at=unixepoch()-1", [])?,
        1
    );
    assert_eq!(
        fetch_bodies(&ctx, &client, &dl, &mut store, inbox, "INBOX", &mut queue).await?,
        1
    );
    assert_eq!(store.body_retry_status(inbox, None, i64::MAX as u64, true)?, (None, 0));
    let requests = requests.lock().unwrap();
    assert_eq!(requests.iter().filter(|v| *v == "good").count(), 1);
    assert_eq!(requests.iter().filter(|v| *v == "bad").count(), 2);
    Ok(())
}
